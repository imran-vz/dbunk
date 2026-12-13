//! Run only from tools/native/adapter_fixtures.py against a new loopback fixture.
#[path = "adapter_probe/debug.rs"]
mod debug;
use dbunk_lib::backend::{
    clickhouse::ClickHouseQueryOutcome,
    remote::{schema, CellChange, QueryOutcome, RemoteSession, RowsAction, RowsChange},
    server_tools::server_tools,
    structure_diff::Snapshot,
    *,
};
use serde_json::json;
use std::env;
use uuid::Uuid;

fn id() -> String {
    Uuid::new_v4().to_string()
}

fn designed_table(
    dialect: structure_diff::Dialect,
    namespace: &str,
    name: &str,
) -> Result<String, String> {
    use structure_diff::{
        create::{Column, Initial, Key, Table},
        Dialect::*,
    };
    let (ty, label, key) = match dialect {
        Postgres => ("bigint", "text", Key::Primary),
        Mysql => ("int", "varchar(64)", Key::Primary),
        Sqlite => ("INTEGER", "TEXT", Key::Primary),
        ClickHouse => ("UInt64", "String", Key::Sorting),
        SqlServer => ("int", "nvarchar(60)", Key::Primary),
        Cassandra => ("int", "text", Key::Partition),
    };
    Table {
        dialect,
        namespace: namespace.into(),
        name: name.into(),
        columns: vec![
            Column {
                name: "id".into(),
                data_type: ty.into(),
                nullable: false,
                key,
                initial: (dialect == Postgres).then_some(Initial::Identity),
            },
            Column {
                name: "label".into(),
                data_type: label.into(),
                nullable: true,
                key: Key::None,
                initial: (dialect == Postgres).then(|| Initial::Text("O'Brien".into())),
            },
        ],
    }
    .statement()
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<(), String> {
    if env::var("DBUNK_ADAPTER_FIXTURE").as_deref() != Ok("disposable-loopback") {
        return Err("Run tools/native/adapter_fixtures.py".into());
    }
    let kind = env::args().nth(1).ok_or("missing fixture")?;
    let port = env::args()
        .nth(2)
        .ok_or("missing port")?
        .parse::<u16>()
        .map_err(|_| "invalid port")?;
    let secret = env::var("DBUNK_FIXTURE_SECRET").map_err(|_| "Missing fixture credential")?;
    if kind == "postgres" {
        let ddl = designed_table(structure_diff::Dialect::Postgres, "public", "designed")?;
        let client = debug::dial(port, &secret).await?;
        client
            .batch_execute(&ddl)
            .await
            .map_err(|e| e.to_string())?;
        let row = client
            .query_one(
                "INSERT INTO public.designed DEFAULT VALUES RETURNING id,label",
                &[],
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(row.get::<_, i64>(0), 1);
        assert_eq!(row.get::<_, String>(1), "O'Brien");
    }
    if kind == "postgres-debug" {
        return tokio::time::timeout(
            std::time::Duration::from_secs(35),
            debug::run(port, &secret),
        )
        .await
        .map_err(|_| "Debugger timed out")?;
    }
    let root = tempfile::tempdir().map_err(|_| "Cannot create profile")?;
    let backend =
        Backend::create_native_profile(&root.path().canonicalize().unwrap().join("profile"))
            .await?;
    backend
        .configure_development_credentials(DevelopmentStorageMode::PlainSqlite, None)
        .await?;
    if kind == "sqlite" || kind == "sqlcipher" {
        let path = root.path().join("scratch.sqlite");
        let mut settings = DevelopmentSqliteConnection {
            name: kind.clone(),
            path: path.to_string_lossy().into_owned(),
            options: AdapterOptions {
                sqlcipher: kind == "sqlcipher",
                sqlite_pragmas: Some("temp_store=memory,recursive_triggers=on,synchronous=full,wal_autocheckpoint=750".into()),
                ..Default::default()
            },
            environment: DevelopmentEnvironment::Test,
            safe_mode: DevelopmentSafeMode::Strict,
            read_only: false,
        };
        settings.options.sqlite_extensions.push(SqliteExtension {
            path: env::var("DBUNK_EXTENSION").map_err(|_| "Missing fixture extension")?,
            sha256: env::var("DBUNK_EXTENSION_PIN").map_err(|_| "Missing fixture hash")?,
            entry_point: Some("sqlite3_fixture_init".into()),
        });
        let key = if settings.options.sqlcipher {
            secret
        } else {
            String::new()
        };
        backend
            .create_sqlite_database(settings.clone(), key.clone())
            .await?;
        let mut archive = settings.clone();
        archive.path = root
            .path()
            .join("archive.sqlite")
            .to_string_lossy()
            .into_owned();
        archive.options.sqlcipher = true;
        archive.options.cipher_kdf_iter = Some(17000);
        let archive_key = id();
        backend
            .create_sqlite_database(archive.clone(), archive_key.clone())
            .await?;
        settings.options.sqlite_attachments = serde_json::from_value(json!([{
            "schema": "archive", "path": archive.path, "key":"passphrase","kdfIter":17000
        }]))
        .unwrap();
        let keys = json!({"archive": archive_key}).to_string();
        let form = DevelopmentEngineConnection::SQLite(settings);
        let saved = backend
            .save_engine_with_credentials(None, form.clone(), key, keys, Default::default())
            .await?;
        assert!(matches!(
            backend
                .test_engine_with_credentials(
                    Some(saved.id.clone()),
                    form.clone(),
                    String::new(),
                    String::new()
                )
                .await?,
            DevelopmentConnectionTest::Reachable { .. }
        ));
        let wrong = backend
            .test_engine_with_credentials(
                Some(saved.id.clone()),
                form,
                String::new(),
                json!({"archive":"wrong"}).to_string(),
            )
            .await;
        assert!(
            matches!(wrong, Ok(DevelopmentConnectionTest::Failed { .. })),
            "Incorrect attachment passphrase accepted"
        );
        let session = std::sync::Arc::new(backend.open_sqlite_session(saved.id).await?);
        session.execute(session.ticket(),
            "CREATE TEMP TABLE extension_check(n INTEGER CHECK(n=42)); INSERT INTO extension_check VALUES (dbunk_answer());".into(),true).await.map_err(|e|e.to_string())?;
        assert!(session
            .execute(
                session.ticket(),
                "SELECT load_extension('not-a-library')".into(),
                true
            )
            .await
            .is_err());
        session
            .execute(
                session.ticket(),
                "CREATE TABLE archive.notes (body TEXT)".into(),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let result = session
            .execute(
                session.ticket(),
                designed_table(structure_diff::Dialect::Sqlite, "main", "items")?,
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert!(matches!(
            result,
            sqlite_session::SqliteExecution::Completed { .. }
        ));
        for (name, sql) in server_tools("SQLite") {
            let outcome = session
                .execute(session.ticket(), sql.into(), true)
                .await
                .map_err(|e| format!("{name}: {e}"))?;
            assert!(
                matches!(outcome, sqlite_session::SqliteExecution::Completed { .. }),
                "{name}"
            );
        }
        exercise_grid(Grid::Sqlite(&session), "main", "items").await?;
        session
            .execute(session.ticket(), "DELETE FROM items".into(), true)
            .await
            .map_err(|e| e.to_string())?;
        session
            .execute(
                session.ticket(),
                "CREATE TABLE shape_target(id INTEGER PRIMARY KEY)".into(),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let sqlite_shape =
            |table: &str| session.structure(session.ticket(), "main".into(), table.to_owned());
        let ddl = migration(
            Snapshot::sqlite(
                "main",
                "items",
                &sqlite_shape("items").await.map_err(|e| e.to_string())?,
            )?,
            Snapshot::sqlite(
                "main",
                "shape_target",
                &sqlite_shape("shape_target")
                    .await
                    .map_err(|e| e.to_string())?,
            )?,
        )?;
        session
            .execute(session.ticket(), ddl, true)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            sqlite_shape("shape_target")
                .await
                .map_err(|e| e.to_string())?
                .columns
                .len(),
            2
        );
        session.execute(session.ticket(),"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10001) INSERT INTO items SELECT i,hex(zeroblob(384)) || replace(hex(zeroblob(128)),'0','&') FROM n".into(),true).await.map_err(|e|e.to_string())?;
        let emit = |path: &std::path::Path, format, gzip| {
            tokio::task::block_in_place(|| {
                table_stream::export(
                    &tokio::runtime::Handle::current(),
                    path,
                    format,
                    gzip,
                    &result_files::Cancellation::default(),
                    |sink| async {
                        session
                            .export_table(session.ticket(), "main".into(), "items".into(), sink)
                            .await
                            .map_err(|e| e.to_string())
                    },
                )
            })
        };
        let before = root.path().join("original.csv");
        let after = root.path().join("edited.csv.gz");
        let report = root.path().join("comparison.json");
        let export = emit(&before, table_stream::Format::Csv, false)?;
        assert_eq!(export.rows, 10001);
        assert!(export.bytes > 8 * 1024 * 1024);
        session.execute(session.ticket(),"DELETE FROM items WHERE id = 2; UPDATE items SET label=NULL WHERE id=9999; INSERT INTO items VALUES (50000,'new')".into(),true).await.map_err(|e|e.to_string())?;
        assert_eq!(emit(&after, table_stream::Format::Csv, true)?.rows, 10001);
        let streamed_book = root.path().join("streamed.xlsx");
        assert_eq!(
            emit(&streamed_book, table_stream::Format::Xlsx, false)?.rows,
            10001
        );
        let mut archive =
            zip::ZipArchive::new(std::fs::File::open(&streamed_book).unwrap()).unwrap();
        assert!(archive.by_name("xl/worksheets/sheet1.xml").unwrap().size() > 16 * 1024 * 1024);
        let diff = tokio::task::block_in_place(|| {
            dataset::compare_files(
                &before,
                &streamed_book,
                &["id".into()],
                false,
                &report,
                &result_files::Cancellation::default(),
            )
        })?;
        assert_eq!(
            (diff.changed, diff.added, diff.missing, diff.unchanged),
            (1, 1, 1, 9999)
        );
        let content: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(report).unwrap()).unwrap();
        assert_eq!(content["differences"].as_array().unwrap().len(), 3);
        let batch = tokio::task::block_in_place(|| {
            delimited::read_range(
                &after,
                false,
                "9997-10001",
                &result_files::Cancellation::default(),
            )
        })?;
        assert_eq!((batch.first, batch.last, batch.total), (9997, 10001, 10001));
        let selected = delimited::parse(batch.text.as_bytes(), false)?;
        let target = Grid::Sqlite(&session);
        assert!(target.browse("main", "shape_target").await?.is_empty());
        target
            .apply(grid_changes::Change {
                namespace: "main".into(),
                table: "shape_target".into(),
                action: grid_changes::Action::Insert,
                columns: selected.columns,
                rows: selected.rows.clone(),
            })
            .await?;
        let pin = tokio::task::block_in_place(|| {
            grid_changes::TablePin::capture(
                &tokio::runtime::Handle::current(),
                &result_files::Cancellation::default(),
                |sink| async {
                    session
                        .export_table(session.ticket(), "main".into(), "shape_target".into(), sink)
                        .await
                        .map_err(|e| e.to_string())
                },
            )
        })?;
        let copied = target.browse("main", "shape_target").await?;
        assert_eq!(copied.len(), 5);
        assert!(selected.rows.iter().all(|row| copied.contains(row)));
        let workbook = root.path().join("rows.xlsx");
        let expected = vec![Some("980001".to_owned()), Some("雪, A&B".to_owned())];
        tokio::task::block_in_place(|| {
            let sheet = result_files::XlsxTable {
                columns: &["id", "label"],
                rows: &[&expected],
                source_columns: None,
                sheet_name: "Export",
                null_as: "\\N",
                source: result_files::Source {
                    completeness: result_files::Completeness::Complete,
                    scope: result_files::Scope::RetainedRows,
                    row_count: 1,
                },
            };
            let token = result_files::Cancellation::default();
            let data = result_files::prepare_xlsx(&sheet, result_files::Compression::None, &token)
                .map_err(|e| e.to_string())?;
            result_files::publish_new(data, &workbook, &token).map_err(|e| e.to_string())?;
            verify_file_import(
                grid_changes::Driver::SQLite(session.clone()),
                "main",
                "shape_target",
                &workbook,
                1,
            )
        })?;
        assert!(target
            .browse("main", "shape_target")
            .await?
            .contains(&expected));
        let missing = tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Handle::current();
            let token = result_files::Cancellation::default();
            let newer = grid_changes::TablePin::capture(&runtime, &token, |sink| async {
                session
                    .export_table(session.ticket(), "main".into(), "shape_target".into(), sink)
                    .await
                    .map_err(|e| e.to_string())
            })?;
            let keys = ["id".into()];
            let report = dataset::compare_tables(
                &newer,
                &pin,
                &keys,
                &root.path().join("table-report.json"),
                &token,
            )?;
            assert_eq!((report.unchanged, report.missing), (5, 1));
            dataset::select_rows(
                &runtime,
                &newer,
                &pin,
                &keys,
                dataset::TableSubset::SourceOnly,
                &token,
            )
        })?;
        assert_eq!(missing.rows(), 1);
        session
            .execute(session.ticket(), "DELETE FROM shape_target".into(), true)
            .await
            .map_err(|e| e.to_string())?;
        assert!(target.browse("main", "shape_target").await?.is_empty());
        tokio::task::block_in_place(|| {
            let cancel = result_files::Cancellation::default();
            let review = grid_changes::FileImport::review_pin(
                grid_changes::Driver::SQLite(session.clone()),
                "main".into(),
                "shape_target".into(),
                &pin,
                "",
                &cancel,
            )?;
            assert_eq!(review.rows(), 5);
            assert_eq!(review.apply(&cancel)?.applied, 5);
            Ok::<_, String>(())
        })?;
        assert_eq!(target.browse("main", "shape_target").await?, copied);
        tokio::task::block_in_place(|| {
            let cancel = result_files::Cancellation::default();
            let review = grid_changes::FileImport::review_pin(
                grid_changes::Driver::SQLite(session.clone()),
                "main".into(),
                "shape_target".into(),
                &missing,
                "",
                &cancel,
            )?;
            assert_eq!(review.apply(&cancel)?.applied, 1);
            Ok::<_, String>(())
        })?;
        let synced = target.browse("main", "shape_target").await?;
        assert_eq!(synced.len(), 6);
        assert!(synced.contains(&expected));
        session
            .execute(
                session.ticket(),
                "UPDATE shape_target SET label = 'changed ' || id WHERE id <> 980001".into(),
                true,
            )
            .await
            .map_err(|e| e.to_string())?;
        let mut changed = target.browse("main", "shape_target").await?;
        changed.retain(|row| row != &expected);
        changed.reverse();
        let columns = vec!["id".into(), "label".into()];
        let replacements = tokio::task::block_in_place(|| {
            let runtime = tokio::runtime::Handle::current();
            let token = result_files::Cancellation::default();
            let destination = grid_changes::TablePin::capture(&runtime, &token, |sink| async {
                session
                    .export_table(session.ticket(), "main".into(), "shape_target".into(), sink)
                    .await
                    .map_err(|e| e.to_string())
            })?;
            let updates = dataset::select_rows(
                &runtime,
                &pin,
                &destination,
                &["id".into()],
                dataset::TableSubset::ChangedSource,
                &token,
            )?;
            assert_eq!(updates.rows(), 5);
            assert!(updates.matched_updates(&columns, &copied, &token).is_err());
            updates.matched_updates(&columns, &changed, &token)
        })?;
        target
            .apply(grid_changes::Change {
                namespace: "main".into(),
                table: "shape_target".into(),
                columns,
                rows: changed,
                action: grid_changes::Action::UpdateEach { rows: replacements },
            })
            .await?;
        assert_eq!(target.browse("main", "shape_target").await?, synced);
        session
            .execute(session.ticket(), "DELETE FROM shape_target".into(), true)
            .await
            .map_err(|e| e.to_string())?;
        assert!(target.browse("main", "shape_target").await?.is_empty());
        tokio::task::block_in_place(|| {
            verify_file_import(
                grid_changes::Driver::SQLite(session.clone()),
                "main",
                "shape_target",
                &streamed_book,
                10001,
            )
        })?;
        assert_eq!(target.export("main", "shape_target")?.rows, 10001);
        session.execute(session.ticket(),"CREATE INDEX ix_label ON items(label DESC); CREATE TABLE archive.index_target(id INTEGER PRIMARY KEY, label TEXT)".into(),true).await.map_err(|e|e.to_string())?;
        let source = Snapshot::sqlite(
            "main",
            "items",
            &sqlite_shape("items").await.map_err(|e| e.to_string())?,
        )?;
        let capture =
            || session.structure(session.ticket(), "archive".into(), "index_target".into());
        let index_target = Snapshot::sqlite(
            "archive",
            "index_target",
            &capture().await.map_err(|e| e.to_string())?,
        )?;
        let ddl = structure_diff::compare(&source, &index_target)?
            .migration
            .ok_or("No SQLite index migration")?;
        assert!(ddl.contains("ix_label") && ddl.contains("DESC"), "{ddl}");
        session
            .execute(session.ticket(), ddl, true)
            .await
            .map_err(|e| e.to_string())?;
        assert!(capture()
            .await
            .map_err(|e| e.to_string())?
            .indexes
            .iter()
            .any(|i| i.name == "ix_label"));
        let script = root.path().join("inserts.sql");
        let written = tokio::task::block_in_place(|| {
            dataset::file_insert_script(
                &after,
                false,
                &dataset::Dataset {
                    columns: vec!["id".into(), "label".into()],
                    types: vec!["integer".into(), "text".into()],
                    ..Default::default()
                },
                dataset::ScriptTarget {
                    engine: "SQLite",
                    namespace: "main",
                    table: "imported",
                },
                &script,
                &result_files::Cancellation::default(),
            )
        })?;
        assert_eq!(written, 10001);
        // Execute the fixture's generated statements only on a new private memory database.
        use sqlx::Connection;
        let mut copy = sqlx::SqliteConnection::connect("sqlite::memory:")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("CREATE TABLE imported(id INTEGER PRIMARY KEY, label TEXT)")
            .execute(&mut copy)
            .await
            .map_err(|e| e.to_string())?;
        let script = std::fs::read_to_string(script).unwrap();
        sqlx::raw_sql(&script)
            .execute(&mut copy)
            .await
            .map_err(|e| e.to_string())?;
        let summary:(i64,i64,i64,i64)=sqlx::query_as("SELECT count(*),count(label),sum(id=50000 AND label='new'),sum(id=9999 AND label IS NULL) FROM imported").fetch_one(&mut copy).await.map_err(|e|e.to_string())?;
        assert_eq!(summary, (10001, 10000, 1, 1));
        session.close(std::time::Duration::from_secs(3)).await?;
        backend.shutdown().await?;
        return Ok(());
    }
    let mut form = json!({"name":kind,"host":"127.0.0.1","port":port,"user":"dbunk","environment":"test","safeMode":"strict","readOnly":false});
    let mut extra = match kind.as_str() {
        "postgres" | "postgres-tls" | "postgres-alternate" | "postgres-unix" | "postgres-allow"
        | "postgres-allow-tls" | "postgres-direct" => {
            json!({"engine":"PostgreSQL","database":"postgres","tls":{"mode":"disable"},"driverOptions":{"applicationName":"dbunk_probe","lockTimeoutMs":1200}})
        }
        "mysql" | "mysql-socket" | "mysql-tls" | "mysql-verified" | "mariadb"
        | "mysql-failover" | "mysql-route" | "mysql-legacy" | "mariadb-legacy" | "mysql-sjis"
        | "mariadb-sjis" => {
            json!({"engine":"MySQL","database":"dbunk","ssl":kind=="mysql-tls","options":{"mysqlTls":if kind=="mysql-tls" {"required"} else {"disabled"}}})
        }
        "redis" | "redis-watch" | "redis8-watch" | "redis8" | "redis-unix" | "redis-json"
        | "redis-tls" | "redis-cluster" | "sentinel" => {
            json!({"engine":"Redis","user":if kind.ends_with("-watch") {"watcher"} else {""},"dbNumber":0,"useTls":kind=="redis-tls","verifyTlsCert":true,"options":{"redisResp3":!matches!(kind.as_str(),"redis-unix"|"redis8-watch"),"redisCluster":kind=="redis-cluster"}})
        }
        "clickhouse"
        | "clickhouse-tcp"
        | "clickhouse-tls"
        | "clickhouse-tcp-tls"
        | "clickhouse-tcp-timeout" => {
            json!({"engine":"ClickHouse","database":"default","useHttps":kind.ends_with("-tls"),"urlPath":"","options":{"clickhouseNative":kind.contains("-tcp"),"clickhouseSession":!kind.contains("-tcp"),"clickhouseSettings":"max_block_size=8192,join_algorithm='direct,hash',date_time_input_format=best_effort,optimize_functions_to_subcolumns=true,prefer_column_name_to_alias=true,max_bytes_before_remerge_sort=65536"}})
        }
        "sqlserver" | "sqlserver-tls" | "sqlserver-verified" | "sqlserver-strict"
        | "sqlserver-ae" | "sqlserver-timeout" => {
            json!({"engine":"SQL Server","database":"tempdb","user":"sa","useTls":kind=="sqlserver-tls","verifyTlsCert":false})
        }
        "cassandra" | "cassandra-tls" | "cassandra-auth" | "cassandra-bundle" => {
            json!({"engine":"Cassandra","database":"","user":"","useTls":kind.ends_with("-tls"),"verifyTlsCert":true,"options":{"cassandraPageSize":128,"cassandraPoolSize":2,"cassandraConnectTimeoutMs":15000,"cassandraRequestTimeoutMs":10000,"cassandraSchemaAgreementMs":10000,"cassandraSchemaMetadata":"full","cassandraReadPolicy":if kind=="cassandra" {"speculative"} else {"retry"},"cassandraKeepaliveSecs":20,"compression":"lz4","consistency":"LOCAL_ONE"}})
        }
        _ => return Err("Unknown fixture".into()),
    };
    if kind == "cassandra" {
        extra["options"]["localDc"] = json!("datacenter1");
        extra["options"]["cassandraRouting"] = json!("failover");
        extra["options"]["consistency"] = json!("QUORUM");
        extra["options"]["serialConsistency"] = json!("SERIAL");
    }
    if kind == "cassandra-bundle" {
        form["host"] = json!("bundle.invalid");
        let local = root.path().join("bundle.zip");
        std::fs::copy(env::var("DBUNK_CQL_BUNDLE").unwrap(), &local)
            .map_err(|_| "Could not copy temporary bundle")?;
        extra["options"]["cassandraBundle"] = json!(local);
        extra["useTls"] = json!(true);
    }
    if matches!(kind.as_str(), "cassandra-auth" | "cassandra-bundle") {
        extra["user"] = json!("dbunk");
    }
    #[cfg(unix)]
    let _socket = if matches!(
        kind.as_str(),
        "postgres-unix" | "redis-unix" | "mysql-socket"
    ) {
        let directory = tempfile::Builder::new()
            .prefix("dbunk-socket-")
            .tempdir_in("/tmp")
            .map_err(|e| e.to_string())?;
        let path = directory.path().join(if kind == "postgres-unix" {
            format!(".s.PGSQL.{port}")
        } else {
            "db test.sock".into()
        });
        let socket = tokio::net::UnixListener::bind(&path).map_err(|e| e.to_string())?;
        match kind.as_str() {
            "postgres-unix" => form["host"] = json!(directory.path()),
            "redis-unix" => form["host"] = json!(path),
            _ => extra["options"]["mysqlSocket"] = json!(path),
        }
        let bridge = tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::new();
            while let Ok((mut client, _)) = socket.accept().await {
                clients.spawn(async move {
                    if let Ok(mut server) =
                        tokio::net::TcpStream::connect(("127.0.0.1", port)).await
                    {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    }
                });
            }
        });
        Some((directory, bridge))
    } else {
        None
    };
    if kind == "postgres-alternate" {
        form["port"] = json!(env::var("DBUNK_REFUSED_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap());
        extra["driverOptions"]["alternateHosts"] = json!(format!("127.0.0.1:{port}"));
    }
    if kind == "postgres" {
        extra["driverOptions"]["targetSessionAttrs"] = json!("primary");
        extra["driverOptions"]["loadBalanceHosts"] = json!("random");
    }
    if kind == "postgres-alternate" {
        extra["driverOptions"]["targetSessionAttrs"] = json!("read-write");
    }
    if kind.starts_with("postgres-allow") {
        extra["tls"] = json!({"mode":"allow"});
    }
    if matches!(kind.as_str(), "postgres-tls" | "postgres-direct") {
        if kind == "postgres-direct" {
            extra["driverOptions"]["sslNegotiation"] = json!("direct");
        }
        extra["driverOptions"]["keepalives"] = json!(true);
        extra["driverOptions"]["keepaliveSeconds"] = json!(17);
        extra["driverOptions"]["keepaliveIntervalSeconds"] = json!(7);
        extra["driverOptions"]["keepaliveCount"] = json!(4);
        extra["driverOptions"]["sslMinProtocolVersion"] = json!("TLSv1.3");
        extra["driverOptions"]["sslMaxProtocolVersion"] = json!("TLSv1.3");
        extra["driverOptions"]["channelBinding"] = json!("require");
        extra["tls"] = json!({"mode":"verify-full","serverName":"localhost","rootCertPath":env::var("DBUNK_CA").unwrap()});
    }
    if kind.starts_with("sqlserver") {
        extra["options"] = json!({"sqlConnectTimeoutMs":30000,"sqlQueryTimeoutMs":100000,"sqlPacketSize":4096,"sqlWorkstationId":"dbunk-fixture","sqlApplicationName":"dbunk-test","sqlLanguage":"us_english","sqlDateFormat":"ymd","sqlLockTimeoutMs":1500,"transactionIsolation":"READ COMMITTED"});
    }
    let legacy = match kind.as_str() {
        "mysql-legacy" | "mariadb-legacy" => Some(("latin1", "latin1_swedish_ci", "café")),
        "mysql-sjis" | "mariadb-sjis" => Some(("sjis", "sjis_japanese_ci", "表と雪")),
        _ => None,
    };
    if let Some((charset, collation, _)) = legacy {
        extra["options"]["mysqlCharset"] = json!(charset);
        extra["options"]["mysqlCollation"] = json!(collation);
    }
    if kind.starts_with("mysql") || kind.starts_with("mariadb") {
        extra["options"]["mysqlSqlMode"] = json!("STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION");
        extra["options"]["mysqlLockWaitSecs"] = json!(13);
        extra["options"]["mysqlConnectTimeoutMs"] = json!(15500);
        extra["options"]["mysqlStatementTimeoutMs"] = json!(12345);
        extra["options"]["mysqlWaitTimeoutSecs"] = json!(600);
        extra["options"]["mysqlNetReadTimeoutSecs"] = json!(31);
        extra["options"]["mysqlNetWriteTimeoutSecs"] = json!(62);
        extra["options"]["transactionIsolation"] = json!("READ COMMITTED");
    }
    if matches!(
        kind.as_str(),
        "sqlserver-verified" | "sqlserver-strict" | "sqlserver-ae"
    ) {
        extra["options"]["sqlStrict"] = json!(kind == "sqlserver-strict");
        extra["useTls"] = json!(true);
        extra["verifyTlsCert"] = json!(true);
    }
    match kind.as_str() {
        "mysql-verified" | "sqlserver-verified" | "sqlserver-ae" | "redis-tls"
        | "cassandra-bundle" | "cassandra-tls" => {
            extra["options"]["tlsMaxVersion"] = json!("TLSv1.2");
        }
        "clickhouse-tls" | "clickhouse-tcp-tls" => {
            extra["options"]["tlsMinVersion"] = json!("TLSv1.3");
        }
        "sqlserver-strict" => {
            extra["options"]["tlsMinVersion"] = json!("TLSv1.2");
            extra["options"]["tlsMaxVersion"] = json!("TLSv1.3");
        }
        _ => {}
    }
    if kind == "sqlserver-ae" {
        extra["options"]["sqlKeystore"] = json!(env::var("DBUNK_AE_FILE").unwrap());
        extra["options"]["sqlKeyAlias"] = json!("dbunk-fixture");
        extra["database"] = json!("dbunk_ae");
    }
    if kind == "mysql-verified" {
        extra["ssl"] = json!(true);
        extra["options"]["mysqlTls"] = json!("verify-identity");
        extra["options"]["mysqlClearPassword"] = json!(true);
    }
    if let Ok(ca) = env::var("DBUNK_CA") {
        if !kind.starts_with("postgres") {
            extra["options"]["caPath"] = json!(ca);
            extra["options"]["serverName"] = json!("localhost");
        }
    }
    if kind.starts_with("redis") || kind == "sentinel" {
        if let Ok(peers) = env::var("DBUNK_REDIS_PEERS") {
            extra["options"]["redisPeers"] = json!(peers);
        }
        extra["options"]["redisClientName"] = json!("dbunk-redis-probe");
        extra["options"]["redisConnectTimeoutMs"] = json!(20000);
        extra["options"]["redisCommandTimeoutMs"] = json!(12500);
    }
    if kind.starts_with("clickhouse") {
        extra["options"]["clickhouseConnectTimeoutMs"] = json!(20000);
        extra["options"]["clickhouseQueryTimeoutMs"] = json!(100000);
        extra["options"]["clickhouseBrowseTimeoutMs"] = json!(30000);
        extra["options"]["clickhouseAggregateOutput"] = json!(if kind.contains("-tcp") {
            "hex"
        } else {
            "final"
        });
        extra["options"]["clickhouseCompression"] = json!(match kind.as_str() {
            "clickhouse-tcp" => "lz4",
            "clickhouse-tcp-tls" => "zstd",
            _ => "gzip",
        });
    }
    if kind == "clickhouse-tcp-timeout" {
        extra["options"]["clickhouseQueryTimeoutMs"] = json!(400);
        extra["options"]["clickhouseCompression"] = json!("lz4");
    }
    if kind == "sqlserver-timeout" {
        extra["options"]["sqlQueryTimeoutMs"] = json!(400);
    }
    if kind == "sentinel" {
        extra["options"]["redisSentinel"] = json!("dbunk");
    }
    if kind == "mysql-route" {
        let other = env::var("DBUNK_REPLICA_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap();
        extra["options"]["mysqlTarget"] = json!("read-only");
        extra["options"]["mysqlHosts"] = json!(format!("127.0.0.1:{other}"));
    }
    if kind == "mysql-failover" {
        form["port"] = json!(env::var("DBUNK_REFUSED_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap());
        extra["options"]["mysqlHosts"] = json!(format!("127.0.0.1:{port}"));
        extra["options"]["mysqlTarget"] = json!("read-write");
        extra["options"]["mysqlBalanceHosts"] = json!(true);
    }
    form.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    if kind == "postgres" {
        let mut wrong = form.clone();
        wrong["driverOptions"]["targetSessionAttrs"] = json!("standby");
        let standby = serde_json::from_value(wrong).map_err(|e| e.to_string())?;
        assert!(matches!(
            backend
                .test_development_engine_connection(None, standby, secret.clone())
                .await?,
            DevelopmentConnectionTest::Failed { .. }
        ));
    }
    if kind == "mysql-route" {
        for (target, balanced, both, expected) in [
            ("read-only", false, false, false),
            ("read-only", true, true, true),
            ("read-write", true, true, true),
        ] {
            let mut candidate = form.clone();
            if !both {
                candidate["options"]["mysqlHosts"] = json!(null);
            }
            candidate["options"]["mysqlBalanceHosts"] = json!(balanced);
            candidate["options"]["mysqlTarget"] = json!(target);
            let outcome = backend
                .test_development_engine_connection(
                    None,
                    serde_json::from_value(candidate).unwrap(),
                    secret.clone(),
                )
                .await?;
            assert_eq!(
                matches!(outcome, DevelopmentConnectionTest::Reachable { .. }),
                expected,
                "{outcome:?}"
            );
        }
        let failure = backend
            .test_development_engine_connection(
                None,
                serde_json::from_value(form.clone()).unwrap(),
                id(),
            )
            .await?;
        assert!(matches!(failure, DevelopmentConnectionTest::Failed { .. }));
    }
    if let Ok(cert) = env::var("DBUNK_CLIENT_CERT") {
        let missing = serde_json::from_value(form.clone()).map_err(|e| e.to_string())?;
        let rejected = backend
            .test_development_engine_connection(None, missing, secret.clone())
            .await?;
        if !matches!(rejected, DevelopmentConnectionTest::Failed { .. }) {
            return Err(
                "The server accepted a connection without the required client certificate".into(),
            );
        }
        let key = env::var("DBUNK_CLIENT_KEY").map_err(|_| "Missing client key")?;
        if kind.starts_with("postgres") {
            form["tls"]["clientCertPath"] = json!(cert);
            form["tls"]["clientKeyPath"] = json!(key);
        } else {
            form["options"]["clientCert"] = json!(cert);
            form["options"]["clientKey"] = json!(key);
        }
    }
    if env::var("DBUNK_CA").is_ok() && !kind.starts_with("postgres-allow") {
        let mut wrong = form.clone();
        let key = if matches!(kind.as_str(), "postgres-tls" | "postgres-direct") {
            "tls"
        } else {
            "options"
        };
        wrong[key]["serverName"] = json!("wrong-name.invalid");
        let wrong = serde_json::from_value(wrong).map_err(|e| e.to_string())?;
        let rejected = backend
            .test_engine_with_credentials(
                None,
                wrong,
                secret.clone(),
                env::var("DBUNK_AE_PASS").unwrap_or_default(),
            )
            .await;
        if !matches!(rejected, Ok(DevelopmentConnectionTest::Failed { .. })) {
            return Err("Wrong TLS identity did not produce a failed connection".into());
        }
    }
    if kind == "mysql-verified" {
        let mut untrusted = form.clone();
        untrusted["options"]["caPath"] = json!(env::var("DBUNK_OTHER_CA").unwrap());
        let untrusted = serde_json::from_value(untrusted).map_err(|e| e.to_string())?;
        let rejected = backend
            .test_engine_with_credentials(None, untrusted, secret.clone(), String::new())
            .await;
        if !matches!(rejected, Ok(DevelopmentConnectionTest::Failed { .. })) {
            return Err("MySQL accepted a certificate from an untrusted issuer".into());
        }
    }
    if matches!(kind.as_str(), "postgres-tls" | "postgres-direct") {
        let mut incompatible = form.clone();
        incompatible["driverOptions"]["sslMinProtocolVersion"] = json!("TLSv1.2");
        incompatible["driverOptions"]["sslMaxProtocolVersion"] = json!("TLSv1.2");
        let settings = serde_json::from_value(incompatible).map_err(|e| e.to_string())?;
        let blocked = backend
            .test_engine_with_credentials(None, settings, secret.clone(), String::new())
            .await?;
        if !matches!(blocked, DevelopmentConnectionTest::Failed { .. }) {
            return Err("TLSv1.2 client unexpectedly accepted a TLSv1.3-only server".into());
        }
    }
    if matches!(
        kind.as_str(),
        "sqlserver-verified" | "sqlserver-ae" | "redis-tls"
    ) {
        let mut incompatible = form.clone();
        incompatible["options"]["tlsMinVersion"] = json!("TLSv1.3");
        incompatible["options"]["tlsMaxVersion"] = json!("TLSv1.3");
        let settings = serde_json::from_value(incompatible).map_err(|e| e.to_string())?;
        let blocked = backend
            .test_engine_with_credentials(
                None,
                settings,
                secret.clone(),
                env::var("DBUNK_AE_PASS").unwrap_or_default(),
            )
            .await?;
        if !matches!(blocked, DevelopmentConnectionTest::Failed { .. }) {
            return Err("TLSv1.3 client accepted a TLSv1.2-only fixture".into());
        }
    }
    if kind == "cassandra-tls" {
        let mut wrong = form.clone();
        wrong["options"]["cassandraPeers"] =
            json!(format!("10.0.0.2=127.0.0.1:{port}@wrong-name.invalid"));
        let wrong = serde_json::from_value(wrong).map_err(|e| e.to_string())?;
        let rejected = backend
            .test_engine_with_credentials(None, wrong, secret.clone(), String::new())
            .await;
        if !matches!(rejected, Ok(DevelopmentConnectionTest::Failed { .. })) {
            return Err("Cassandra did not enforce the per-peer TLS identity".into());
        }
        form["options"]
            .as_object_mut()
            .unwrap()
            .remove("serverName");
        form["options"]["cassandraPeers"] = json!(format!("10.0.0.2=127.0.0.1:{port}@localhost"));
    }
    if kind == "mysql" {
        let path = root.path().join("server.pem");
        std::fs::copy(env::var("DBUNK_MYSQL_KEY").unwrap(), &path).map_err(|e| e.to_string())?;
        form["options"]["mysqlNoKeyRetrieval"] = json!(true);
        for user in ["dbunk", "dbunk_sha"] {
            let mut trial = form.clone();
            trial["user"] = json!(user);
            let login =
                |data| backend.test_development_engine_connection(None, data, secret.clone());
            let settings = |data| serde_json::from_value(data).map_err(|e| e.to_string());
            let refused = login(settings(trial.clone())?).await?;
            assert!(
                matches!(refused, DevelopmentConnectionTest::Failed { .. }),
                "unexpected unpinned MySQL login {user}: {refused:?}"
            );
            trial["options"]["mysqlServerKey"] = json!(path);
            let accepted = login(settings(trial.clone())?).await?;
            assert!(
                matches!(accepted, DevelopmentConnectionTest::Reachable { .. }),
                "pinned MySQL login {user}: {accepted:?}"
            );
            if user == "dbunk_sha" {
                trial["options"]["mysqlNoKeyRetrieval"] = json!(false);
                trial["options"]["mysqlServerKey"] = json!(null);
                let retrieved = login(settings(trial)?).await?;
                assert!(
                    matches!(retrieved, DevelopmentConnectionTest::Reachable { .. }),
                    "retrieved MySQL login: {retrieved:?}"
                );
            }
        }
        form["options"]["mysqlServerKey"] = json!(path);
    }
    if kind == "mariadb" {
        let probe = serde_json::from_value(form.clone()).map_err(|e| e.to_string())?;
        let denied = backend
            .test_development_engine_connection(None, probe, Uuid::new_v4().to_string())
            .await?;
        assert!(matches!(denied, DevelopmentConnectionTest::Failed { .. }));
    }
    let form: DevelopmentEngineConnection =
        serde_json::from_value(form).map_err(|e| e.to_string())?;
    let sentinel = if kind == "sqlserver-ae" {
        env::var("DBUNK_AE_PASS").unwrap()
    } else if kind == "sentinel" {
        env::var("DBUNK_SENTINEL_SECRET").unwrap()
    } else {
        String::new()
    };
    let saved = backend
        .save_engine_with_credentials(None, form, secret, sentinel, Default::default())
        .await?;
    let id_conn = saved.id;
    let settings = saved.settings.ok_or("profile did not round trip")?;
    let tested = backend
        .test_development_engine_connection(Some(id_conn.clone()), settings.clone(), String::new())
        .await?;
    if !matches!(tested, DevelopmentConnectionTest::Reachable { .. }) {
        return Err(format!("probe: {tested:?}"));
    }
    match settings {
        DevelopmentEngineConnection::MySQL(_) => {
            if kind == "mysql" {
                // Change just the PEM bytes. The same mathematical key would
                // authenticate, but a saved identity must not follow rotation.
                let path = root.path().join("server.pem");
                let key = std::fs::read(&path).unwrap();
                let mut changed = key.clone();
                changed.push(b'\n');
                std::fs::write(&path, &changed).unwrap();
                let blocked = backend
                    .health_check_development_connection(id_conn.clone())
                    .await?;
                assert!(matches!(blocked, DevelopmentConnectionTest::Failed { .. }));
                std::fs::write(&path, key).unwrap();
            }
            if kind == "mysql-failover" {
                assert!(matches!(
                    backend
                        .health_check_development_connection(id_conn.clone())
                        .await?,
                    DevelopmentConnectionTest::Reachable { .. }
                ));
            }
            let mut session = backend
                .open_mysql_session(id_conn.clone())
                .await
                .map_err(|e| format!("{e:?}"))?;
            if kind == "mysql-verified" {
                let negotiated = session
                    .query(
                        "SHOW SESSION STATUS LIKE 'Ssl_version'".into(),
                        None,
                        true,
                        session.request_id(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                assert_eq!(negotiated.rows[0][1].as_deref(), Some("TLSv1.2"));
            }
            if matches!(kind.as_str(), "mysql" | "mariadb" | "mysql-verified") {
                use mysql_sessions::{MySqlCancel, MySqlSessionError};
                use std::time::Duration;
                for sql in [
                    "SELECT SLEEP(8)",
                    "SELECT 1 FROM (SELECT 1) AS t WHERE SLEEP(8) = 0",
                ] {
                    let request = session.request_id();
                    let attempt = async {
                        let query = session.query(sql.into(), None, true, request);
                        let cancel = async {
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            backend.cancel_mysql_query(&session, request).await
                        };
                        tokio::join!(query, cancel)
                    };
                    let (result, stopped) = tokio::time::timeout(Duration::from_secs(4), attempt)
                        .await
                        .map_err(|_| "MySQL command did not stop")?;
                    assert_eq!(stopped?, MySqlCancel::Interrupted);
                    assert!(
                        matches!(result, Err(MySqlSessionError::Cancelled)),
                        "SLEEP outcome {result:?}"
                    );
                }
            }
            let rows = session
                .query(
                    "SELECT 42, NULL, @@session.innodb_lock_wait_timeout".into(),
                    None,
                    false,
                    session.request_id(),
                )
                .await
                .map_err(|e| format!("{e:?}"))?;
            assert_eq!(rows.rows[0], [Some("42".into()), None, Some("13".into())]);
            if let Some((charset, collation, value)) = legacy {
                let table = format!("rows_{charset}");
                let settings=session.query(format!("SELECT @@character_set_client,@@character_set_connection,@@character_set_results,@@collation_connection,'{value}'"),None,false,session.request_id()).await.map_err(|e|e.to_string())?;
                assert_eq!(
                    settings.rows[0],
                    ["utf8mb4", charset, "utf8mb4", collation, value].map(|s| Some(s.to_owned()))
                );
                session.query(format!("CREATE TABLE {table}(id INT PRIMARY KEY, note VARCHAR(80) CHARACTER SET {charset} NOT NULL) ENGINE=InnoDB"),Some("dbunk".into()),true,session.request_id()).await.map_err(|e|e.to_string())?;
                assert!(session
                    .query(
                        format!("INSERT INTO {table} VALUES(1, '🌧')"),
                        None,
                        true,
                        session.request_id()
                    )
                    .await
                    .is_err());
                let insert = |text: &str| grid_changes::Change {
                    namespace: "dbunk".into(),
                    table: table.clone(),
                    columns: vec!["id".into(), "note".into()],
                    action: grid_changes::Action::Insert,
                    rows: vec![vec![Some("2".into()), Some(text.into())]],
                };
                assert!(session
                    .review_rows(session.request_id(), insert("🌧"))
                    .await
                    .is_err());
                Grid::Mysql(&session).apply(insert(value)).await?;
                let rows = session
                    .query(
                        format!("SELECT note FROM {table}"),
                        None,
                        false,
                        session.request_id(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                assert_eq!(rows.rows, vec![vec![Some(value.to_owned())]]);
                session.close().await;
                backend.shutdown().await?;
                return Ok(());
            }
            let timing = if kind == "mariadb" {
                "ROUND(@@session.max_statement_time * 1000)"
            } else {
                "@@session.max_execution_time"
            };
            let settings=session.query(format!("SELECT {timing},@@session.wait_timeout,@@session.net_read_timeout,@@session.net_write_timeout"),None,false,session.request_id()).await.map_err(|e| format!("{e:?}"))?;
            assert_eq!(
                settings.rows[0],
                ["12345", "600", "31", "62"].map(|v| Some(v.to_string()))
            );
            if kind == "mysql-route" {
                let role = session
                    .query(
                        "SELECT @@global.read_only".into(),
                        None,
                        false,
                        session.request_id(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                assert_eq!(role.rows[0][0].as_deref(), Some("1"));
                session.close().await;
                backend.shutdown().await?;
                return Ok(());
            }
            for (name, sql) in server_tools("MySQL") {
                session
                    .query(sql.into(), Some("dbunk".into()), true, session.request_id())
                    .await
                    .map_err(|e| format!("{name}: {e}"))?;
            }
            let table = format!("items_{}", kind.replace('-', "_"));
            session
                .query(
                    designed_table(structure_diff::Dialect::Mysql, "dbunk", &table)?,
                    Some("dbunk".into()),
                    true,
                    session.request_id(),
                )
                .await
                .map_err(|e| e.to_string())?;
            if kind == "mysql-failover" {
                session.query("CREATE TABLE seed_route(id INT PRIMARY KEY AUTO_INCREMENT, label VARCHAR(64) NOT NULL) ENGINE=InnoDB".into(),Some("dbunk".into()),true,session.request_id()).await.map_err(|e|e.to_string())?;
                exercise_seed(&backend, session.connection_id()).await?;
                // Seed admission retires outstanding grid sessions before writing.
                session = backend
                    .open_mysql_session(id_conn)
                    .await
                    .map_err(|e| format!("Reload after seed: {e:?}"))?;
                assert_eq!(Grid::Mysql(&session).export("dbunk", "seed_route")?.rows, 3);
            }
            exercise_grid(Grid::Mysql(&session), "dbunk", &table).await?;
            if matches!(kind.as_str(), "mysql" | "mariadb") {
                conflict_on_last_page(
                    grid_changes::Driver::MySql(session.clone(), session.data_epoch()),
                    "dbunk",
                    &table,
                )?;
                assert_eq!(Grid::Mysql(&session).export("dbunk", &table)?.rows, 1001);
                import_generated(
                    grid_changes::Driver::MySql(session.clone(), session.data_epoch()),
                    "dbunk",
                    &table,
                    10001,
                )?;
                assert_eq!(Grid::Mysql(&session).export("dbunk", &table)?.rows, 11002);
            }
            let target = format!("{table}_target");
            session
                .query(
                    format!("CREATE TABLE {target}(id INT PRIMARY KEY) ENGINE=InnoDB"),
                    Some("dbunk".into()),
                    true,
                    session.request_id(),
                )
                .await
                .map_err(|e| e.to_string())?;
            let mysql_shape = |table: &str| session.structure("dbunk".into(), table.to_owned());
            if matches!(kind.as_str(), "mysql-verified" | "mariadb") {
                for statement in [
                    "CREATE TABLE hidden_columns (id INT NOT NULL DEFAULT 7 INVISIBLE PRIMARY KEY, label VARCHAR(20), `extra``flag` VARBINARY(5) INVISIBLE) ENGINE=InnoDB",
                    "INSERT INTO hidden_columns (id,label,`extra``flag`) VALUES (42,'NULL',X'00FF')",
                ] {
                    session.query(statement.into(),Some("dbunk".into()),true,session.request_id()).await.map_err(|e|e.to_string())?;
                }
                let (sink, mut receiver) =
                    table_stream::channel(result_files::Cancellation::default());
                session
                    .export_table(
                        session.request_id(),
                        "dbunk".into(),
                        "hidden_columns".into(),
                        sink,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let batch = receiver.recv().await.ok_or("Missing invisible columns")?;
                assert_eq!(batch.columns, ["id", "label", "extra`flag"]);
                assert_eq!(
                    batch.rows[0],
                    [
                        Some("42".into()),
                        Some("NULL".into()),
                        Some("0x00ff".into())
                    ]
                );
                session.query("CREATE TABLE literal_names (`NULL` VARCHAR(10) DEFAULT 'NULL', missing VARCHAR(10))".into(),Some("dbunk".into()),true,session.request_id()).await.map_err(|e| e.to_string())?;
                let shape = mysql_shape("literal_names")
                    .await
                    .map_err(|e| e.to_string())?;
                assert_eq!(shape.columns[0].name, "NULL");
                let literal = if kind == "mariadb" { "'NULL'" } else { "NULL" };
                assert_eq!(shape.columns[0].default_value.as_deref(), Some(literal));
                assert!(shape.columns[1].default_value.is_none());
            }
            let ddl = migration(
                Snapshot::mysql(
                    "dbunk",
                    &table,
                    &mysql_shape(&table).await.map_err(|e| e.to_string())?,
                )?,
                Snapshot::mysql(
                    "dbunk",
                    &target,
                    &mysql_shape(&target).await.map_err(|e| e.to_string())?,
                )?,
            )?;
            session
                .query(ddl, Some("dbunk".into()), true, session.request_id())
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(
                mysql_shape(&target)
                    .await
                    .map_err(|e| e.to_string())?
                    .columns
                    .len(),
                2
            );
            if matches!(kind.as_str(), "mysql" | "mariadb") {
                session
                    .query(
                        format!("CREATE INDEX ix_label ON {table}(label)"),
                        Some("dbunk".into()),
                        true,
                        session.request_id(),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                let diff = structure_diff::compare(
                    &Snapshot::mysql(
                        "dbunk",
                        &table,
                        &mysql_shape(&table).await.map_err(|e| e.to_string())?,
                    )?,
                    &Snapshot::mysql(
                        "dbunk",
                        &target,
                        &mysql_shape(&target).await.map_err(|e| e.to_string())?,
                    )?,
                )?;
                let ddl = diff.migration.ok_or("No MySQL index migration")?;
                assert!(ddl.contains("ix_label"), "{ddl}");
                session
                    .query(ddl, Some("dbunk".into()), true, session.request_id())
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(mysql_shape(&target)
                    .await
                    .map_err(|e| e.to_string())?
                    .indexes
                    .iter()
                    .any(|i| i.name == "ix_label"));
            }
            session.close().await;
        }
        DevelopmentEngineConnection::Redis(_) => {
            let session = backend.open_redis_session(id_conn).await?;
            verify_redis_name(&session).await?;
            binary_keys(&session, &kind).await?;
            if kind == "redis-json" {
                exercise_redis_json(&session).await?;
            }
            let _info = session.overview().await.map_err(|e| format!("{e:?}"))?;
            for key in ["alpha", "beta"] {
                let result = session
                    .run(
                        vec![
                            b"SET".to_vec(),
                            key.as_bytes().to_vec(),
                            key.as_bytes().to_vec(),
                        ],
                        true,
                    )
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                assert!(
                    matches!(result, RedisConsoleOutcome::Reply { .. }),
                    "{result:?}"
                );
            }
            let mut cursor = None;
            let mut keys = Vec::new();
            for _ in 0..20 {
                let page = session
                    .scan(0, cursor, "*")
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                keys.extend(page.keys.into_iter().map(|key| key.name));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            assert!(keys.contains(&b"alpha".to_vec()) && keys.contains(&b"beta".to_vec()));
            if kind == "redis-cluster" {
                let tokens = |command: &str| {
                    command
                        .split_whitespace()
                        .map(|word| word.as_bytes().to_vec())
                        .collect()
                };
                let multi = "MGET beta missing alpha beta";
                let outcome = session
                    .run(tokens(multi), false)
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(
                    matches!(outcome, RedisConsoleOutcome::NeedsConfirmation { .. }),
                    "{outcome:?}"
                );
                for (command, expected) in [
                    (
                        multi,
                        RedisValue::Array(vec![
                            RedisValue::Text("beta".into()),
                            RedisValue::Nil,
                            RedisValue::Text("alpha".into()),
                            RedisValue::Text("beta".into()),
                        ]),
                    ),
                    ("EXISTS alpha beta alpha", RedisValue::Int(3)),
                ] {
                    let reply = session
                        .run(tokens(command), true)
                        .await
                        .map_err(|e| e.to_string())?;
                    assert!(
                        matches!(&reply, RedisConsoleOutcome::Reply {value, truncated:false,..} if value==&expected),
                        "{reply:?}"
                    );
                }
                for command in [
                    "XADD {events}a * f a",
                    "XADD {events}b * f b",
                    "XREAD COUNT 2 STREAMS {events}a {events}b 0 0",
                    "DEL {events}a {events}b",
                ] {
                    let reply = session
                        .run(tokens(command), true)
                        .await
                        .map_err(|e| e.to_string())?;
                    assert!(
                        matches!(
                            &reply,
                            RedisConsoleOutcome::Reply {
                                value: RedisValue::Text(_)
                                    | RedisValue::Array(_)
                                    | RedisValue::Int(2),
                                truncated: false,
                                ..
                            }
                        ),
                        "{reply:?}"
                    );
                }
            }
            if kind == "sentinel" {
                redirect_fixture_sentinel(port).await?;
                let first = session
                    .run(
                        vec![
                            b"SET".to_vec(),
                            b"withheld".to_vec(),
                            b"should never be sent".to_vec(),
                        ],
                        true,
                    )
                    .await;
                assert!(
                    matches!(first,Err(RedisSessionError::Failed(ref reason)) if reason.contains("new primary")),
                    "{first:?}"
                );
                let page = session
                    .scan(0, None, "*")
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(page.keys.is_empty());
                verify_redis_name(&session).await?;
                let written = session
                    .run(
                        vec![b"SET".to_vec(), b"resumed".to_vec(), b"yes".to_vec()],
                        true,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                assert!(matches!(written, RedisConsoleOutcome::Reply { .. }));
                let page = session
                    .scan(0, None, "*")
                    .await
                    .map_err(|e| e.to_string())?;
                assert_eq!(page.keys[0].name, b"resumed");
            }
        }
        DevelopmentEngineConnection::ClickHouse(_) => {
            let session = backend
                .open_clickhouse_session(id_conn)
                .await
                .map_err(|e| e.message)?;
            if kind == "clickhouse-tcp-timeout" {
                let result = session.query("SELECT sleep(3)", true, &id()).await;
                if !matches!(result,Err(ref error) if matches!(error.kind,clickhouse::ClickHouseErrorKind::Timeout))
                {
                    return Err("Expected a ClickHouse client-side timeout".into());
                }
                session.close().await;
                backend.shutdown().await?;
                return Ok(());
            }
            let _catalog = session.catalog().await.map_err(|e| e.message)?;
            let ClickHouseQueryOutcome::Rows(settings) = session.query("SELECT toUInt8(getSetting('prefer_column_name_to_alias')),toUInt64(getSetting('max_bytes_before_remerge_sort'))", true, &id()).await.map_err(|e|e.message)? else {return Err("Expected ClickHouse settings".into())};
            assert_eq!(settings.rows[0], [Some("1".into()), Some("65536".into())]);
            for sql in [
                "CREATE TEMPORARY TABLE session_check (id UInt64)",
                "INSERT INTO session_check SELECT toUInt64(42)",
                "SELECT id, CAST(NULL AS Nullable(String)) FROM session_check",
            ] {
                let ClickHouseQueryOutcome::Rows(rows) = session
                    .query(sql, true, &id())
                    .await
                    .map_err(|e| e.message)?
                else {
                    return Err("Unexpected confirmation".into());
                };
                if sql.starts_with("SELECT") {
                    assert_eq!(rows.rows[0], [Some("42".into()), None]);
                }
            }
            for sql in [
                "CREATE TEMPORARY TABLE ins (id UInt64, s String DEFAULT 'ok')",
                "INSERT INTO ins(id,s) VALUES (1,'one'), (2,'two')",
                "INSERT INTO ins(id) VALUES (3)",
                "SELECT id,s FROM ins ORDER BY id",
            ] {
                let ClickHouseQueryOutcome::Rows(rows) = session
                    .query(sql, true, &id())
                    .await
                    .map_err(|e| e.message)?
                else {
                    return Err("Expected rows".into());
                };
                if sql.starts_with("SELECT") {
                    assert_eq!(
                        rows.rows,
                        vec![
                            vec![Some("1".to_string()), Some("one".to_string())],
                            vec![Some("2".to_string()), Some("two".to_string())],
                            vec![Some("3".to_string()), Some("ok".to_string())],
                        ]
                    );
                }
            }
            // Use the app's actual writer for both protocols. The ClickHouse
            // VALUES parser can misread a fractional wall time before 1970.
            let precise = format!("precise_types_{}", kind.replace('-', "_"));
            session.query(&format!("CREATE TABLE default.{precise} (u UInt256, i Int256, d Decimal(38,9), t DateTime64(4, 'UTC')) ENGINE=MergeTree ORDER BY u"),true,&id()).await.map_err(|e|e.message)?;
            let expected = vec![
                Some("115792089237316195423570985008687907853269984665640564039457584007913129639935".into()),
                Some("-57896044618658097711785492504343953926634992332820282019728792003956564819968".into()),
                Some("123456789012345678901.123456789".into()), Some("1969-12-31 23:59:59.9999".into())];
            Grid::ClickHouse(&session)
                .apply(grid_changes::Change {
                    namespace: "default".into(),
                    table: precise.clone(),
                    columns: vec!["u".into(), "i".into(), "d".into(), "t".into()],
                    action: grid_changes::Action::Insert,
                    rows: vec![expected.clone()],
                })
                .await?;
            let sql = format!("SELECT u,i,d,toString(t) FROM default.{precise}");
            let ClickHouseQueryOutcome::Rows(rows) = session
                .query(&sql, true, &id())
                .await
                .map_err(|e| e.message)?
            else {
                return Err("Unexpected confirmation".into());
            };
            assert_eq!(rows.rows[0], expected);
            if kind.contains("-tcp") {
                for sql in [
                    r#"SELECT '{"id":42,"s":"ok","nested":{"b":true}}'::JSON, 'hello'::Dynamic, CAST(toUInt64(123), 'Variant(String, UInt64)')"#,
                    r#"SELECT '{"id":42,"s":"ok"}'::JSON(max_dynamic_paths=0), 'hello'::Dynamic(max_types=0), CAST(toUInt64(123), 'Variant(String, UInt64)')"#,
                ] {
                    let ClickHouseQueryOutcome::Rows(rows) = session
                        .query(sql, true, &id())
                        .await
                        .map_err(|e| format!("Native JSON: {}", e.message))?
                    else {
                        return Err("Expected JSON results".into());
                    };
                    let value: serde_json::Value =
                        serde_json::from_str(rows.rows[0][0].as_deref().unwrap())
                            .map_err(|e| e.to_string())?;
                    assert_eq!(value["id"], 42, "{value:?}");
                    assert_eq!(value["s"], "ok");
                    if sql.contains("nested") {
                        assert_eq!(value["nested"]["b"], true);
                    }
                    assert_eq!(rows.rows[0][1].as_deref(), Some("hello"));
                    assert_eq!(rows.rows[0][2].as_deref(), Some("123"));
                }
                let ClickHouseQueryOutcome::Rows(block) = session.query(
                    r#"SELECT CAST([['a','b'],['c']], 'Dynamic(max_types=0)'), CAST(map('x', [1,2]), 'Dynamic(max_types=0)'), CAST(toDateTime64('2025-02-03 01:02:03.123456', 6, 'UTC'), 'Dynamic(max_types=0)'), CAST('{"items":[{"k":1},{"k":2}]}','JSON(max_dynamic_paths=0)')"#,
                    true, &id()
                ).await.map_err(|e|format!("Native dynamic overflow: {}",e.message))? else { return Err("Expected shared Dynamic results".into()); };
                let row = &block.rows[0];
                let json = |n: usize| {
                    serde_json::from_str::<serde_json::Value>(row[n].as_deref().unwrap()).unwrap()
                };
                assert_eq!(json(0), serde_json::json!([["a", "b"], ["c"]]));
                assert_eq!(json(1), serde_json::json!({"x":[1,2]}));
                assert_eq!(row[2].as_deref(), Some("2025-02-03T01:02:03.123456+00:00"));
                assert_eq!(json(3), serde_json::json!({"items":[{"k":1},{"k":2}]}));
                for (query, expected) in [
                    ("SELECT quantileExactInclusiveState(0.5)(toUInt16(number)),quantileExactExclusiveState(0.5)(toUInt16(number)),quantileTimingState(0.5)(toUInt16(number)),quantileTimingWeightedState(0.5)(toUInt16(42),toUInt64(50)),toUInt16(9876) FROM numbers(4)",
                      json!([{"samples":[0,1,2,3]},{"samples":[0,1,2,3]},{"samples":[0,1,2,3]},{"count":200,"buckets":[[42,200]],"overflow":0},9876])),
                    ("SELECT quantileTimingState(0.5)(toUInt32(1026 + number%2)),toUInt8(7) FROM numbers(12000)",json!([{"count":12000,"buckets":[[1024,12000]],"overflow":0},7])),
                    ("SELECT quantileExactWeightedState(0.5)(toUInt16(42),toUInt16(number+1)),quantileBFloat16State(0.5)(toFloat32(1.5)),sumArrayState([number,number+1]),sumForEachState([number,number+1]),toUInt8(7) FROM numbers(4)",json!([{"weightedSamples":[[42,10]]},{"weightedSamples":[[1.5,4]]},{"sum":16},{"forEach":[{"sum":6},{"sum":10}]},7])),
                    ("SELECT histogramState(3)(number),toUInt8(7) FROM numbers(3)",json!([{"lower":0,"upper":2,"points":[[0,1],[1,1],[2,1]]},7]))
                ] {
                    let ClickHouseQueryOutcome::Rows(values) = session.query(query,true,&id()).await.map_err(|e|format!("{query}: {}",e.message))? else {return Err("Missing aggregate results".into())};
                    let cells = values.rows[0].iter().map(|v|serde_json::from_str::<serde_json::Value>(v.as_deref().unwrap()).unwrap()).collect();
                    assert_eq!(serde_json::Value::Array(cells), expected,"{query}");
                }
                let ClickHouseQueryOutcome::Rows(states) = session.query(
                    "SELECT countState(), sumState(toInt32(number)-2), avgState(number), minState(toString(number)), maxState(number), groupArrayState(number), sumSimpleState(number), toUInt8(77) FROM numbers(3)",
                    true,&id()
                ).await.map_err(|e|format!("Aggregate states: {}",e.message))? else {return Err("No aggregate state results".into())};
                let state = &states.rows[0];
                for (n, expected) in [
                    serde_json::json!({"count":3}),
                    serde_json::json!({"sum":-3}),
                    serde_json::json!({"sum":3,"count":3}),
                    serde_json::json!({"min":"0"}),
                    serde_json::json!({"max":2}),
                    serde_json::json!({"groupArray":[0,1,2]}),
                ]
                .iter()
                .enumerate()
                {
                    assert_eq!(
                        &serde_json::from_str::<serde_json::Value>(state[n].as_deref().unwrap())
                            .unwrap(),
                        expected
                    );
                }
                assert_eq!(state[6].as_deref(), Some("3"));
                assert_eq!(state[7].as_deref(), Some("77"));
                for (sql, checks) in [
                    ("SELECT varPopState(toFloat32(number)), kurtPopState(number), covarSampState(number,2*number), corrState(number,2*number), varPopStableState(number), corrStableState(number,2*number), simpleLinearRegressionState(number,2*number), toUInt8(91) FROM numbers(3)",
                    &[("sumSquares",5.),("sumFourth",17.),("sumXY",10.),("sumYY",20.),("m2",2.),("coMoment",4.),("sumXX",5.)][..]),
                    ("SELECT avgWeightedState(number,number+1), anyHeavyState(toUInt8(7)), groupBitOrState(toUInt16(number)), groupBitAndState(toUInt8(number+1)), groupBitXorState(number), toUInt8(91) FROM numbers(3)",
                    &[("weightedSum",8.),("counter",3.),("bitOr",3.),("bitAnd",0.),("bitXor",3.)][..])
                ] {
                    let ClickHouseQueryOutcome::Rows(states) = session.query(sql,true,&id()).await.map_err(|e|format!("Native statistics {sql}: {}",e.message))? else{return Err("Missing statistics states".into())};
                    for (index, (field, expected)) in checks.iter().enumerate() {
                        let value: serde_json::Value = serde_json::from_str(states.rows[0][index].as_deref().unwrap()).unwrap();
                        assert_eq!(value[field].as_f64(),Some(*expected),"{field}: {value}");
                    }
                    assert_eq!(states.rows[0][checks.len()].as_deref(),Some("91"));
                }
                let nullable = "SELECT countIfState(number>0), sumIfState(number,number>0), argMaxState(toNullable(toString(number)),number), minState(CAST(NULL AS Nullable(UInt64))), uniqExactState(toNullable(number)), groupArrayState(toNullable(number)), toUInt8(91) FROM numbers(3)";
                let ClickHouseQueryOutcome::Rows(states) = session
                    .query(nullable, true, &id())
                    .await
                    .map_err(|e| format!("Native nullable aggregates: {}", e.message))?
                else {
                    return Err("Missing nullable states".into());
                };
                let state_at = |column: usize| {
                    serde_json::from_str::<serde_json::Value>(
                        states.rows[0][column].as_deref().unwrap(),
                    )
                    .unwrap()
                };
                assert_eq!(state_at(0)["count"], 2);
                assert_eq!(state_at(1)["sum"], 3);
                assert_eq!(state_at(2)["argMax"], "2");
                assert_eq!(state_at(3)["empty"], true);
                assert_eq!(state_at(4)["uniqExact"].as_array().unwrap().len(), 3);
                assert_eq!(state_at(5)["groupArray"].as_array().unwrap().len(), 3);
                assert_eq!(states.rows[0][6].as_deref(), Some("91"));
                for (query, key, count) in [
                    ("topKState(2)(toUInt32(number % 2))", json!(0), 3),
                    ("topKState(2)(toUInt256(number%2))", json!(0), 3),
                    ("topKState(2)(toBool(number%2))", json!(false), 3),
                    ("topKState(2)([toString(number%2)])", json!(["0"]), 3),
                    ("topKState(2)([toDate(number%2)])", json!(["1970-01-01"]), 3),
                    (
                        "topKState(2)(map(toUInt16(number%2),toUInt16(number%2)))",
                        json!([[0, 0]]),
                        3,
                    ),
                    (
                        "topKWeightedIfState(2)(toNullable(number%2),number+1,number<10)",
                        json!(0),
                        9,
                    ),
                    (
                        "topKWeightedState(2, 3, 'counts')(toString(number%2),toUInt64(number+1))",
                        json!("0"),
                        9,
                    ),
                    ("approx_top_kState(2,10)(toInt16(number%2))", json!(0), 3),
                    (
                        "approx_top_sumState(2,10)(toUInt16(number%2),number+1)",
                        json!(0),
                        9,
                    ),
                    (
                        "topKState(2)(tuple(toUInt8(number%2),'a'))",
                        json!([0, "a"]),
                        3,
                    ),
                    ("topKState(2)([toUInt16(number%2)])", json!([0]), 3),
                    ("topKState(2)(toNullable(toUInt16(number%2)))", json!(0), 3),
                    (
                        "topKWeightedState(2)(toNullable(number%2),number+1)",
                        json!(0),
                        9,
                    ),
                    ("topKIfState(2)(number%2,number%2=0)", json!(0), 3),
                    (
                        "topKState(2)(toFixedString(toString(number%2),1))",
                        json!("0"),
                        3,
                    ),
                    ("topKState(2)(toDecimal64(number%2,2))", json!(0.0), 3),
                    ("topKState(2)(toDate(number%2))", json!("1970-01-01"), 3),
                ] {
                    let sql = format!("SELECT {query},toUInt8(91) FROM numbers(5)");
                    let ClickHouseQueryOutcome::Rows(states) = session
                        .query(&sql, true, &id())
                        .await
                        .map_err(|e| format!("Reading {query} failed: {}", e.message))?
                    else {
                        return Err("Expected Top-K state".into());
                    };
                    let row = &states.rows[0];
                    let state: serde_json::Value =
                        serde_json::from_str(row[0].as_deref().unwrap()).unwrap();
                    assert_eq!(
                        state["counters"][0],
                        json!({"key":key,"count":count,"error":0}),
                        "{query} {state}"
                    );
                    assert_eq!(row[1].as_deref(), Some("91"));
                }
                let empty_sql = "SELECT topKState(2)(CAST(NULL AS Nullable(UInt32))), toUInt8(91) FROM numbers(5)";
                let ClickHouseQueryOutcome::Rows(empty) = session
                    .query(empty_sql, true, &id())
                    .await
                    .map_err(|e| format!("Reading all-null Top-K failed: {}", e.message))?
                else {
                    return Err("Missing empty Top-K state".into());
                };
                let state: serde_json::Value =
                    serde_json::from_str(empty.rows[0][0].as_deref().unwrap()).unwrap();
                assert_eq!(state["counters"], json!([]));
                assert_eq!(empty.rows[0][1].as_deref(), Some("91"));
                let dense = "SELECT uniqHLL12State(number), uniqCombinedState(12)(number), uniqCombined64State(12)(number), uniqCombinedState(12)(toString(number)), argMinState(toString(number),number), argMaxState(number,toString(number)), toUInt8(91) FROM numbers(1024)";
                let medium = "SELECT uniqCombinedState(number),uniqCombined64State(number),toUInt8(91) FROM numbers(25)";
                for (sql, key, length, fields) in
                    [(dense, "ranks", 4096, 4), (medium, "hashes", 25, 2)]
                {
                    let ClickHouseQueryOutcome::Rows(states) = session
                        .query(sql, true, &id())
                        .await
                        .map_err(|e| format!("Distinct aggregate decoding: {}", e.message))?
                    else {
                        return Err("Missing distinct aggregate states".into());
                    };
                    let row = &states.rows[0];
                    let decode = |i: usize| {
                        serde_json::from_str::<serde_json::Value>(row[i].as_deref().unwrap())
                            .unwrap()
                    };
                    for column in 0..fields {
                        assert_eq!(decode(column)[key].as_array().unwrap().len(), length);
                    }
                    if sql == dense {
                        assert_eq!(decode(4), json!({"argMin":"0","min":0}));
                        assert_eq!(decode(5), json!({"argMax":999,"max":"999"}));
                    }
                    assert_eq!(row.last().unwrap().as_deref(), Some("91"));
                }
                for (sql,keys) in [
                    ("SELECT uniqHLL12State(number), uniqHLL12State(toString(number)), uniqCombinedState(number), uniqCombined64State(number), toUInt8(91) FROM numbers(3)", &["keys","hashes","hashes","hashes"][..]),
                    ("SELECT quantileState(0.5)(number), groupArraySampleState(2)(number), toUInt8(91) FROM numbers(3)",&["samples","groupArraySample"][..]),
                    ("SELECT uniqExactState(number), uniqExactState(toString(number)), uniqState(number), groupUniqArrayState(number), quantileExactState(0.5)(number), quantileTDigestState(0.5)(number), groupArrayLastState(2)(number), toUInt8(91) FROM numbers(3)",
                     &["uniqExact","uniqExactHashes","hashes","groupUniqArray","samples","centroids","groupArrayLast"][..]),
                    ("SELECT groupArrayState(tuple(toUInt8(number), [toString(number), 'b'])) AS a, groupUniqArrayState([toUInt16(number)]) AS b, uniqExactState(number, toString(number)) AS c, toUInt8(91) FROM numbers(3)",
                     &["groupArray","groupUniqArray","uniqExactHashes"][..]),
                ]{
                    let ClickHouseQueryOutcome::Rows(states)=session.query(sql,true,&id()).await.map_err(|e|format!("Native aggregate decoding: {}",e.message))? else{return Err("Missing native states".into())};
                    let row=&states.rows[0];
                    for (column,&key) in keys.iter().enumerate(){
                        let value:serde_json::Value=serde_json::from_str(row[column].as_deref().unwrap()).unwrap();
                        assert_eq!(value[key].as_array().ok_or_else(||format!("No {key} array: {value}"))?.len(),if matches!(key,"groupArrayLast"|"groupArraySample"){2}else{3});
                        if key=="groupArrayLast"{assert_eq!(value["totalValues"],3);}
                        if key=="groupArray"{assert_eq!(value[key][0],json!([0,["0","b"]]));}
                    }
                    assert_eq!(row[keys.len()].as_deref(),Some("91"));
                }
                for sql in [
                    "CREATE TEMPORARY TABLE precise (id UInt64, price Decimal(38,9), tags Array(String), item Tuple(Int32,String), matrix Array(Array(Int32)))",
                    r"INSERT INTO precise (id,price,tags,item,matrix) VALUES (1,1234567890123456789012345678.123456789,['it''s','a\nb'],(-7,'x\\y'),[[1,2],[3]]),(2,-0.010000001,[],(8,'ok'),[[],[4]])",
                    "SELECT toString(price), tags[2], tupleElement(item,2), matrix[1][2] FROM precise ORDER BY id",
                ]{
                    let ClickHouseQueryOutcome::Rows(rows)=session.query(sql,true,&id()).await.map_err(|e|e.message)? else{return Err("Unexpected confirmation".into())};
                    if sql.starts_with("SELECT"){
                        assert_eq!(rows.rows[0],[Some("1234567890123456789012345678.123456789".into()),Some("a\nb".into()),Some("x\\y".into()),Some("2".into())]);
                        assert_eq!(rows.rows[1][0].as_deref(),Some("-0.010000001"));
                    }
                }
                for sql in [
                    "CREATE TEMPORARY TABLE map_probe (id UInt64, tags Map(String, Array(Int32)))",
                    "INSERT INTO map_probe VALUES (1, map('k',[1,2])), (2, {'k':[3]})",
                    "SELECT id, tags, tags['k'][1] FROM map_probe ORDER BY id",
                    "SELECT CAST(tuple(1, 'x'), 'Tuple(id UInt8, label String)'), [toDate32('1960-01-01')], CAST((1., 2.),'Point'), true",
                    r#"SELECT CAST('{"name":"tea","qty":7}', 'JSON') SETTINGS output_format_native_write_json_as_string=1"#,
                    "SELECT NULL, CAST(toUInt64(42), 'Variant(String, UInt64)'), toIntervalDay(5), toDateTime64(0, 3, 'UTC')",
                ] {
                    let ClickHouseQueryOutcome::Rows(rows) = session.query(sql, true, &id()).await.map_err(|e| format!("{sql}: {}",e.message))? else {
                        return Err("Unexpected confirmation".into())
                    };
                    if sql.starts_with("SELECT id") {
                        assert_eq!(rows.rows[0][1].as_deref(), Some(r#"{"k":[1,2]}"#));
                        assert_eq!(rows.rows[1][2].as_deref(),Some("3"));
                    } else if sql.contains("output_format_native_write_json_as_string") {
                        let value = serde_json::from_str::<serde_json::Value>(rows.rows[0][0].as_deref().unwrap()).unwrap();
                        assert_eq!(value,json!({"name":"tea","qty":7}));
                    } else if sql.starts_with("SELECT CAST") {
                        assert_eq!(rows.rows[0],[Some(r#"{"id":1,"label":"x"}"#.into()),Some(r#"["1960-01-01"]"#.into()),Some("(1,2)".into()),Some("true".into())]);
                    } else if sql.starts_with("SELECT NULL") {
                        assert_eq!(&rows.rows[0][..3], &[None,Some("42".into()),Some("5".into())]);
                    }
                }
            }
            let table = format!("grid_{}", kind.replace('-', "_"));
            let ddl = designed_table(structure_diff::Dialect::ClickHouse, "default", &table)?;
            session
                .query(&ddl, true, &id())
                .await
                .map_err(|e| e.message)?;
            exercise_grid(Grid::ClickHouse(&session), "default", &table).await?;
            let null_table = format!("nulls_{table}");
            let create = format!("CREATE TABLE default.{null_table} ENGINE=MergeTree ORDER BY id AS SELECT number AS id, multiIf(number=0,NULL,number=1,'NULL',number=2,'ᴺᵁᴸᴸ','') AS note, toUInt256('115792089237316195423570985008687907853269984665640564039457584007913129639935') AS wide, CAST('12345678901234567890123456789.123456789','Decimal(38,9)') AS exact, inf AS nonfinite FROM numbers(4)");
            session
                .query(&create, true, &id())
                .await
                .map_err(|e| e.message)?;
            let (sink, mut reader) = table_stream::channel(result_files::Cancellation::default());
            session.export_table("default", &null_table, sink).await?;
            let mut data = reader
                .recv()
                .await
                .ok_or("Missing ClickHouse NULL fixture")?;
            data.rows.sort_by(|a, b| a[0].cmp(&b[0]));
            assert_eq!(data.rows.len(), 4);
            for (row, note) in data
                .rows
                .iter()
                .zip([None, Some("NULL"), Some("ᴺᵁᴸᴸ"), Some("")])
            {
                assert_eq!(row[1].as_deref(), note);
                assert_eq!(row[2].as_deref(),Some("115792089237316195423570985008687907853269984665640564039457584007913129639935"));
                assert_eq!(
                    row[3].as_deref(),
                    Some("12345678901234567890123456789.123456789")
                );
                assert_eq!(row[4].as_deref(), Some("inf"));
            }
            let states_table = format!("states_{table}");
            let create=format!("CREATE TABLE default.{states_table} ENGINE = MergeTree ORDER BY id AS SELECT toUInt8(42) AS id, sumState(number) AS `net total`, topKState(1)(toUInt32(7)) AS popular FROM numbers(4)");
            session
                .query(&create, true, &id())
                .await
                .map_err(|e| e.message)?;
            let page = session
                .browse("default", &states_table, None, 0, 5, &id())
                .await
                .map_err(|e| format!("Aggregate output: {}", e.message))?;
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0][0].as_deref(), Some("42"));
            assert_eq!(page.columns[1].name, "net total");
            if kind.contains("-tcp") {
                assert_eq!(page.rows[0][1].as_deref(), Some("0600000000000000"));
                assert!(page.rows[0][2]
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit())));
            } else {
                assert_eq!(page.rows[0][1].as_deref(), Some("6"));
                assert_eq!(page.rows[0][2].as_deref(), Some("[7]"));
            }
            let path = root.path().join("states.csv");
            tokio::task::block_in_place(|| {
                table_stream::export(
                    &tokio::runtime::Handle::current(),
                    &path,
                    table_stream::Format::Csv,
                    false,
                    &result_files::Cancellation::default(),
                    |sink| session.export_table("default", &states_table, sink),
                )
            })?;
            let data = delimited::parse(&std::fs::read(path).map_err(|e| e.to_string())?, false)?;
            assert_eq!(data.columns, ["id", "net total", "popular"]);
            assert_eq!(data.rows, page.rows);
            if matches!(kind.as_str(), "clickhouse" | "clickhouse-tcp") {
                import_generated(
                    grid_changes::Driver::ClickHouse(session.clone(), session.data_epoch()),
                    "default",
                    &table,
                    10001,
                )?;
                assert_eq!(
                    Grid::ClickHouse(&session).export("default", &table)?.rows,
                    11002
                );
            }
            let target = format!("{table}_target");
            session
                .query(
                    &format!(
                        "CREATE TABLE default.{target} (id UInt64) ENGINE=MergeTree ORDER BY id"
                    ),
                    true,
                    &id(),
                )
                .await
                .map_err(|e| e.message)?;
            let ddl = migration(
                Snapshot::tabular(
                    "ClickHouse",
                    "default",
                    &table,
                    &session
                        .structure("default", &table, &id())
                        .await
                        .map_err(|e| e.message)?,
                )?,
                Snapshot::tabular(
                    "ClickHouse",
                    "default",
                    &target,
                    &session
                        .structure("default", &target, &id())
                        .await
                        .map_err(|e| e.message)?,
                )?,
            )?;
            session
                .query(&ddl, true, &id())
                .await
                .map_err(|e| e.message)?;
            assert_eq!(
                session
                    .structure("default", &target, &id())
                    .await
                    .map_err(|e| e.message)?
                    .columns
                    .len(),
                2
            );
            session
                .query(
                    &format!(
                        "ALTER TABLE default.{table} ADD INDEX ix_id id TYPE minmax GRANULARITY 2"
                    ),
                    true,
                    &id(),
                )
                .await
                .map_err(|e| e.message)?;
            let diff = structure_diff::compare(
                &Snapshot::tabular(
                    "ClickHouse",
                    "default",
                    &table,
                    &session
                        .structure("default", &table, &id())
                        .await
                        .map_err(|e| e.message)?,
                )?,
                &Snapshot::tabular(
                    "ClickHouse",
                    "default",
                    &target,
                    &session
                        .structure("default", &target, &id())
                        .await
                        .map_err(|e| e.message)?,
                )?,
            )?;
            let sql = diff.migration.ok_or("No ClickHouse index migration")?;
            assert!(
                sql.contains("ix_id") && sql.contains("GRANULARITY 2"),
                "{sql}"
            );
            session
                .query(&sql, true, &id())
                .await
                .map_err(|e| e.message)?;
            assert!(session
                .structure("default", &target, &id())
                .await
                .map_err(|e| e.message)?
                .skip_indexes
                .iter()
                .any(|i| i.name == "ix_id"));
            for (tool, sql) in server_tools("ClickHouse") {
                session
                    .query(sql, true, &id())
                    .await
                    .map_err(|e| format!("{tool}: {}", e.message))?;
            }
            session.close().await;
        }
        DevelopmentEngineConnection::SqlServer(_) | DevelopmentEngineConnection::Cassandra(_) => {
            let session = backend.open_remote_session(id_conn.clone()).await?;
            if kind.starts_with("sqlserver") {
                // Cross several negotiated TDS packet boundaries and verify the
                // server received the statement intact on this same socket.
                let sql=format!("SELECT HOST_NAME(), CONVERT(varchar(10), CONNECTIONPROPERTY('net_transport')), net_packet_size, DATALENGTH('{}') FROM sys.dm_exec_connections WHERE session_id = @@SPID","x".repeat(18_000));
                let QueryOutcome::Results(results) = session.query(&sql, None, &id()).await? else {
                    return Err("Expected SQL Server connection properties".into());
                };
                let row = &results[0].rows[0];
                assert_eq!(row[0].as_deref(), Some("dbunk-fixture"));
                assert_eq!(row[1].as_deref(), Some("TCP"));
                let bytes = row[2].as_deref().unwrap().parse::<u32>().unwrap();
                // Login requests 4096. TLS peers can negotiate a different
                // payload size. The LOGIN7 wire test checks the exact request.
                if matches!(kind.as_str(), "sqlserver" | "sqlserver-timeout") {
                    assert_eq!(bytes, 4096);
                } else {
                    assert!((512..=16383).contains(&bytes));
                }
                assert_eq!(row[3].as_deref(), Some("18000"));
            }
            if kind == "sqlserver-timeout" {
                let sql = "WAITFOR DELAY '00:00:03'";
                let result = match session.query(sql, None, &id()).await {
                    Ok(QueryOutcome::NeedsConfirmation(_, review)) => {
                        session.query(sql, Some(review), &id()).await
                    }
                    result => result,
                };
                if !matches!(result,Err(ref message) if message.contains("timed out"))
                    || !session.is_closed()
                {
                    return Err(
                        "Expected an in-flight SQL Server timeout to retire the session".into(),
                    );
                }
                backend.shutdown().await?;
                return Ok(());
            }
            if kind == "sqlserver-ae" {
                use remote::EncryptedParameter;
                assert!(session.always_encrypted());
                let meta = session.structure("dbo", "dbunk_ae_fixture", &id()).await?;
                assert!(
                    meta.columns
                        .iter()
                        .any(|c| c.name == "secret"
                            && c.type_name.contains("ENCRYPTED DETERMINISTIC"))
                );
                assert!(meta
                    .columns
                    .iter()
                    .any(|c| c.name == "quantity" && c.type_name.contains("ENCRYPTED RANDOMIZED")));
                let param = |ty: &str, value: &str| EncryptedParameter {
                    sql_type: ty.into(),
                    value: Some(value.into()),
                };
                let typed_insert =
                    "INSERT INTO dbo.dbunk_ae_types VALUES (1,?,?,?,?,?,?,?,?,?,?,?,?,?,?)";
                let exact = "664613997892457936451903530.140172287";
                let typed = || {
                    vec![
                        param("decimal(38,9)", exact),
                        param("numeric(5,3)", "-12.340"),
                        param("date", "2024-02-29"),
                        param("datetime2(7)", "2025-03-09T02:30:00.1234567"),
                        param("datetimeoffset(7)", "2025-03-09T02:30:00.7654321+05:30"),
                        param("tinyint", "255"),
                        param("smallint", "-32768"),
                        param("real", "1.5"),
                        param("float", "-2.25"),
                        param("datetime", "2025-03-09T02:30:00.003"),
                        param("money", "-1048576.0001"),
                        param("smallmoney", "214748.3647"),
                        param("smalldatetime", "2025-03-09T02:30:00"),
                        param("time(7)", "12:34:56.1230000"),
                    ]
                };
                let QueryOutcome::NeedsConfirmation(_, ticket) = session
                    .query_encrypted(typed_insert, typed(), None, &id())
                    .await?
                else {
                    return Err("Expected review for typed encrypted write".into());
                };
                session
                    .query_encrypted(typed_insert, typed(), Some(ticket), &id())
                    .await?;
                let QueryOutcome::Results(types) = session
                    .query("SELECT * FROM dbo.dbunk_ae_types", None, &id())
                    .await?
                else {
                    return Err("Missing encrypted typed row".into());
                };
                let row = &types[0].rows[0];
                for (index, expected) in [
                    exact,
                    "-12.340",
                    "2024-02-29",
                    "2025-03-09 02:30:00.1234567",
                    "2025-03-09 02:30:00.7654321 +05:30",
                    "255",
                    "-32768",
                    "1.5",
                    "-2.25",
                    "2025-03-09 02:30:00.003",
                    "-1048576.0001",
                    "214748.3647",
                    "2025-03-09 02:30:00.0",
                    "12:34:56.1230000",
                ]
                .into_iter()
                .enumerate()
                {
                    assert_eq!(
                        row[index + 1].as_deref(),
                        Some(expected),
                        "encrypted field {index}"
                    );
                }
                let sql = "SELECT id,secret,quantity FROM dbo.dbunk_ae_fixture WHERE secret = ?";
                let QueryOutcome::Results(sets) = session
                    .query_encrypted(sql, vec![param("nvarchar", "fixture π")], None, &id())
                    .await?
                else {
                    return Err("Expected decrypted SELECT".into());
                };
                assert_eq!(
                    sets[0].rows[0],
                    [
                        Some("1".into()),
                        Some("fixture π".into()),
                        Some("42".into())
                    ]
                );
                let insert = "INSERT INTO dbo.dbunk_ae_fixture (id,secret,quantity) VALUES (2,?,?)";
                let params = |n: &str| vec![param("nvarchar", "second"), param("int", n)];
                let QueryOutcome::NeedsConfirmation(_, ticket) = session
                    .query_encrypted(insert, params("77"), None, &id())
                    .await?
                else {
                    return Err("Expected review for encrypted write".into());
                };
                assert!(session
                    .query_encrypted(insert, params("78"), Some(ticket), &id())
                    .await
                    .is_err());
                session
                    .query_encrypted(insert, params("77"), Some(ticket), &id())
                    .await?;
                let QueryOutcome::Results(sets) = session
                    .query_encrypted(sql, vec![param("nvarchar", "second")], None, &id())
                    .await?
                else {
                    return Err("Expected encrypted insert".into());
                };
                assert_eq!(sets[0].rows[0][2].as_deref(), Some("77"));
                assert_eq!(
                    stream_fixture(true, |sink| session.export_table(
                        "dbo",
                        "dbunk_ae_fixture",
                        sink
                    ))?
                    .rows,
                    2
                );
                assert!(
                    session
                        .query_encrypted(
                            "SELECT secret FROM dbo.dbunk_ae_fixture WHERE id = ?",
                            vec![param("int", "1")],
                            None,
                            &id()
                        )
                        .await
                        .is_err(),
                    "driver sent a plaintext parameter"
                );
                session.close().await;
                backend.shutdown().await?;
                return Ok(());
            }
            if kind == "cassandra-bundle" {
                let QueryOutcome::Results(sets) = session
                    .query("SELECT host_id FROM system.local", None, &id())
                    .await?
                else {
                    return Err("Missing bundled result".into());
                };
                assert_eq!(sets[0].rows.len(), 1);
                session.close().await;
                let path = root.path().join("bundle.zip");
                let mut bytes = std::fs::read(&path).unwrap();
                // Change only the ZIP comment. The otherwise valid bundle is no longer pinned.
                assert!(bytes.ends_with(&[0, 0]));
                let n = bytes.len();
                bytes[n - 2] = 1;
                bytes.push(b'a');
                std::fs::write(&path, bytes).unwrap();
                assert!(
                    backend.open_remote_session(id_conn).await.is_err(),
                    "modified bundle reused a credential"
                );
                backend.shutdown().await?;
                return Ok(());
            }
            if kind == "sqlserver-strict" {
                let QueryOutcome::Results(sets)=session.query("SELECT protocol_version, encrypt_option FROM sys.dm_exec_connections WHERE session_id = @@SPID",None,&id()).await? else{return Err("Could not confirm TDS version".into())};
                assert_eq!(
                    sets[0].rows[0],
                    [Some("134217728".into()), Some("TRUE".into())]
                );
            }
            let table = match kind.as_str() {
                "sqlserver-tls" => "items_tls",
                "sqlserver-strict" => "items_strict",
                _ => "items",
            };
            let designed = if kind.starts_with("cassandra") {
                designed_table(structure_diff::Dialect::Cassandra, "dbunk", "items")?
            } else {
                format!(
                    "{}\nGO\nINSERT INTO dbo.items VALUES(1,N'before')",
                    designed_table(structure_diff::Dialect::SqlServer, "dbo", "items")?
                )
            };
            let (db, setup) = if kind.starts_with("cassandra") {
                ("dbunk",vec![
              "CREATE KEYSPACE dbunk WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
              designed.as_str(),
              "INSERT INTO dbunk.items (id,label) VALUES (1,'before')"])
            } else {
                ("dbo", vec![designed.as_str()])
            };
            for source in setup {
                let owned = source.replace("items", table);
                let sql = owned.as_str();
                let QueryOutcome::NeedsConfirmation(_, review) =
                    session.query(sql, None, &id()).await?
                else {
                    return Err("Expected safety review".into());
                };
                session.query(sql, Some(review), &id()).await?;
            }
            let engine = if kind.starts_with("cassandra") {
                "Cassandra"
            } else {
                "SQL Server"
            };
            if kind == "cassandra" {
                exercise_partition_batch(&session).await?;
                for ddl in [
                    "CREATE KEYSPACE dbunk_target WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
                    "CREATE TABLE dbunk.events (tenant int, seq int, note text STATIC, payload text, points map<text,frozen<list<int>>>, coords tuple<int,text>, embedding vector<float,3>, PRIMARY KEY(tenant,seq))",
                    "CREATE CUSTOM INDEX ix_payload ON dbunk.events(payload) USING 'StorageAttachedIndex'",
                    "CREATE TABLE dbunk_target.events (tenant int, seq int, payload text, PRIMARY KEY(tenant,seq))"
                ] {
                    remote_ddl(&session,ddl).await?;
                }
                let left = session.structure("dbunk", "events", &id()).await?;
                let right = session.structure("dbunk_target", "events", &id()).await?;
                let preview = structure_diff::compare(
                    &Snapshot::tabular(engine, "dbunk", "events", &left)?,
                    &Snapshot::tabular(engine, "dbunk_target", "events", &right)?,
                )?
                .migration
                .ok_or("No Cassandra static column or index preview")?;
                assert!(
                    preview.contains("text STATIC")
                        && preview.contains("StorageAttachedIndex")
                        && ["points", "coords", "embedding"]
                            .iter()
                            .all(|c| preview.contains(c)),
                    "{preview}"
                );
                for statement in preview.lines() {
                    remote_ddl(&session, statement).await?;
                }
                let after = session.structure("dbunk_target", "events", &id()).await?;
                assert!(after
                    .columns
                    .iter()
                    .any(|c| c.name == "note" && c.type_name == "text STATIC"));
                assert!(structure_diff::compare(
                    &Snapshot::tabular(engine, "dbunk", "events", &left)?,
                    &Snapshot::tabular(engine, "dbunk_target", "events", &after)?,
                )?
                .migration
                .is_none());
            }
            if engine == "SQL Server" {
                let QueryOutcome::Results(results) = session
                    .query("SELECT APP_NAME(), @@LOCK_TIMEOUT", None, &id())
                    .await?
                else {
                    return Err("Expected SQL Server session details".into());
                };
                assert_eq!(
                    results[0].rows[0],
                    [Some("dbunk-test".into()), Some("1500".into())]
                );
            }
            for (tool, sql) in server_tools(engine) {
                match session
                    .query(sql, None, &id())
                    .await
                    .map_err(|error| format!("{tool}: {error}"))?
                {
                    QueryOutcome::Results(_) => (),
                    QueryOutcome::NeedsConfirmation(_, review) => {
                        session
                            .query(sql, Some(review), &id())
                            .await
                            .map_err(|error| format!("{tool}: {error}"))?;
                    }
                }
            }
            let catalog = session.catalog().await?;
            assert!(catalog
                .databases
                .iter()
                .any(|d| d.name == db && d.tables.iter().any(|t| t.name == table)));
            let structure = session.structure(db, table, &id()).await?;
            assert_eq!(structure.columns.len(), 2);
            let target = format!("{table}_target");
            remote_ddl(
                &session,
                &format!("CREATE TABLE {db}.{target}(id int PRIMARY KEY)"),
            )
            .await?;
            let ddl = migration(
                Snapshot::tabular(engine, db, table, &structure)?,
                Snapshot::tabular(
                    engine,
                    db,
                    &target,
                    &session.structure(db, &target, &id()).await?,
                )?,
            )?;
            remote_ddl(&session, &ddl).await?;
            assert_eq!(
                session.structure(db, &target, &id()).await?.columns.len(),
                2
            );
            if engine == "SQL Server" {
                let wider = format!("{table}_wider");
                remote_ddl(&session,&format!("CREATE TABLE {db}.{wider}(id int PRIMARY KEY,label nvarchar(60) NULL,amount decimal(18,4) NULL)")).await?;
                remote_ddl(
                    &session,
                    &format!("ALTER TABLE {db}.{target} ADD amount decimal(10,2) NULL"),
                )
                .await?;
                let diff = structure_diff::compare(
                    &Snapshot::tabular(
                        engine,
                        db,
                        &wider,
                        &session.structure(db, &wider, &id()).await?,
                    )?,
                    &Snapshot::tabular(
                        engine,
                        db,
                        &target,
                        &session.structure(db, &target, &id()).await?,
                    )?,
                )?;
                let sql = diff.migration.ok_or("No SQL Server widening suggestion")?;
                assert!(sql.contains("ALTER COLUMN [amount] decimal(18,4) NULL"));
                remote_ddl(&session, &sql).await?;
                let shape = session.structure(db, &target, &id()).await?;
                assert!(shape
                    .columns
                    .iter()
                    .any(|c| c.name == "amount" && c.type_name.contains("decimal(18,4)")));
                remote_ddl(&session,&format!("CREATE NONCLUSTERED INDEX ix_amount ON {db}.{wider}(amount DESC) INCLUDE (id)")).await?;
                let diff = structure_diff::compare(
                    &Snapshot::tabular(
                        engine,
                        db,
                        &wider,
                        &session.structure(db, &wider, &id()).await?,
                    )?,
                    &Snapshot::tabular(engine, db, &target, &shape)?,
                )?;
                let ddl = diff.migration.ok_or("No SQL Server index migration")?;
                assert!(ddl.contains("ix_amount") && ddl.contains("DESC"), "{ddl}");
                remote_ddl(&session, &ddl).await?;
                assert!(session
                    .structure(db, &target, &id())
                    .await?
                    .skip_indexes
                    .iter()
                    .any(|i| i.name == "ix_amount"));
            }
            let page = session.browse(db, table, None, 0, 101, &id()).await?;
            let review = session
                .review_cell(CellChange {
                    epoch: session.data_epoch().unwrap(),
                    database: db.into(),
                    table: table.into(),
                    columns: page.columns.iter().map(|c| c.name.clone()).collect(),
                    row: page.rows[0].clone(),
                    index: 1,
                    value: Some("after".into()),
                })
                .await?;
            session.apply_cell(review, &id()).await?;
            let next = session.browse(db, table, None, 0, 101, &id()).await?;
            assert_eq!(next.rows[0][1].as_deref(), Some("after"));
            exercise_rows(&session, engine, db, table).await?;
            let file = stream_fixture(false, |sink| session.export_table(db, table, sink))?;
            assert_eq!(file.rows, 3);
            if matches!(kind.as_str(), "cassandra" | "sqlserver") {
                let rows = if kind == "sqlserver" {
                    conflict_on_last_page(
                        grid_changes::Driver::Remote(
                            session.clone(),
                            session.data_epoch().unwrap(),
                        ),
                        db,
                        table,
                    )?;
                    assert_eq!(
                        stream_fixture(false, |sink| session.export_table(db, table, sink))?.rows,
                        3
                    );
                    1001
                } else {
                    11
                };
                import_generated(
                    grid_changes::Driver::Remote(session.clone(), session.data_epoch().unwrap()),
                    db,
                    table,
                    rows,
                )?;
                assert_eq!(
                    stream_fixture(false, |sink| session.export_table(db, table, sink))?.rows,
                    rows as u64 + 3
                );
            }
            if engine == "Cassandra" {
                exercise_collections(&session).await?;
                exercise_complex_keys(&session).await?;
            }
            session.close().await;
        }
        DevelopmentEngineConnection::PostgreSQL(pg) => {
            let passfile_profile = pg.clone();
            if kind.starts_with("postgres-allow") {
                use connection_diagnosis::{
                    NativeDiagnosisOutcome, NativeDiagnosisWarning, NativeStageDetail,
                    NativeStageResult,
                };
                let (_control, request) = backend.connection_diagnosis_control()?;
                let report = backend
                    .diagnose_native_connection(request, Some(id_conn.clone()), pg, String::new())
                    .await?;
                let tls = kind.ends_with("-tls");
                assert!(
                    matches!(report.outcome, NativeDiagnosisOutcome::Reachable { .. }),
                    "{report:?}"
                );
                let actual = report.stages.iter().find_map(|stage| match stage.result {
                    NativeStageResult::Passed {
                        detail:
                            Some(NativeStageDetail::Tls {
                                encrypted,
                                certificate_verified,
                                ..
                            }),
                        ..
                    } => Some((encrypted, certificate_verified)),
                    _ => None,
                });
                assert_eq!(actual, Some((tls, false)), "{report:?}");
                assert_eq!(
                    report
                        .warnings
                        .contains(&NativeDiagnosisWarning::NotEncrypted),
                    !tls
                );
            }
            if kind == "postgres"
                || matches!(kind.as_str(), "postgres-tls" | "postgres-direct")
                || kind.starts_with("postgres-allow")
            {
                let doc = backend
                    .open_data_document("fixture", &id(), &id_conn)
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                let capture = |table: &str| {
                    backend.table_structure(
                        &doc,
                        table_structure::TableStructureRequest {
                            schema: "public".into(),
                            table: table.into(),
                            expected: None,
                        },
                    )
                };
                let diff = structure_diff::compare(
                    &Snapshot::postgres(
                        "public",
                        "shape_source",
                        &capture("shape_source")
                            .await
                            .map_err(|e| format!("{e:?}"))?,
                    )?,
                    &Snapshot::postgres(
                        "public",
                        "shape_target",
                        &capture("shape_target")
                            .await
                            .map_err(|e| format!("{e:?}"))?,
                    )?,
                )?;
                let ddl = diff.migration.ok_or("Missing PostgreSQL migration")?;
                assert!(ddl.contains("TYPE pg_catalog.numeric(18,4)"));
                assert!(ddl.contains("ix_amount") && ddl.contains("qty_ok"), "{ddl}");
                assert!(
                    ddl.contains("ix_hash")
                        && ddl.contains("score")
                        && ddl.contains("DEFAULT 7")
                        && ddl.contains("tags")
                        && ddl.contains("due")
                        && ddl.contains("flags"),
                    "{ddl}"
                );
                assert!(ddl.contains("pg_catalog.text") && ddl.contains("shape_target"));
                if kind == "postgres" {
                    let path = root
                        .path()
                        .canonicalize()
                        .unwrap()
                        .join("postgres.parquet.zip");
                    let output = tokio::task::block_in_place(|| {
                        table_stream::export_with_compression(
                            &tokio::runtime::Handle::current(),
                            &path,
                            table_stream::Format::Parquet,
                            export_configurations::ExportCompression::Zip10k,
                            &result_files::Cancellation::default(),
                            |sink| async {
                                backend
                                    .stream_table_export(
                                        &doc,
                                        table_export::TableExportRequest {
                                            schema: "public".into(),
                                            table: "stream_source".into(),
                                            expected: None,
                                        },
                                        sink,
                                    )
                                    .await
                                    .map_err(|e| format!("{e:?}"))
                            },
                        )
                    })?;
                    assert_eq!(output.rows, 50001);
                    let batch = delimited::read_range(
                        &path,
                        false,
                        "50001",
                        &result_files::Cancellation::default(),
                    )?;
                    assert_eq!(
                        delimited::parse(batch.text.as_bytes(), false)?.rows.len(),
                        1
                    );
                    let mut selected = Vec::new();
                    for schema in ["db_source", "db_target"] {
                        let mut side = structure_diff::Selection::new();
                        for name in ["parent", "child"] {
                            let shape = backend
                                .table_structure(
                                    &doc,
                                    table_structure::TableStructureRequest {
                                        schema: schema.into(),
                                        table: name.into(),
                                        expected: None,
                                    },
                                )
                                .await
                                .map_err(|e| format!("{e:?}"))?;
                            side.push(Snapshot::postgres(schema, name, &shape)?)?;
                        }
                        selected.push(side);
                    }
                    let diff = structure_diff::compare_selection(&selected[0], &selected[1])?;
                    let migration = diff.migration.ok_or("Missing selected foreign key")?;
                    assert!(
                        migration.contains("FOREIGN KEY")
                            && migration.contains("db_target")
                            && !migration.contains("db_source"),
                        "{migration}"
                    );
                }
                backend
                    .close_data_document(&doc)
                    .await
                    .map_err(|e| format!("{e:?}"))?;
            }
            if kind == "postgres" {
                let path = root
                    .path()
                    .canonicalize()
                    .unwrap()
                    .join("postgres.parquet.zip");
                tokio::time::timeout(
                    std::time::Duration::from_secs(80),
                    postgres_import(
                        &backend,
                        &id_conn,
                        csv_transfers::CsvInspectionIntent::import(
                            path,
                            csv_transfers::CsvTarget {
                                schema: "public".into(),
                                table: "stream_target".into(),
                            },
                            Default::default(),
                        )
                        .map_err(|e| e.to_string())?,
                        "postgres.parquet.zip",
                    ),
                )
                .await
                .map_err(|_| "PostgreSQL import timed out")?
                .map_err(|e| e.to_string())?;
                let doc = backend
                    .open_data_document("transfer", &id(), &id_conn)
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                let pin = tokio::task::block_in_place(|| {
                    grid_changes::TablePin::capture(
                        &tokio::runtime::Handle::current(),
                        &result_files::Cancellation::default(),
                        |sink| async {
                            backend
                                .stream_table_export(
                                    &doc,
                                    table_export::TableExportRequest {
                                        schema: "public".into(),
                                        table: "stream_target".into(),
                                        expected: None,
                                    },
                                    sink,
                                )
                                .await
                                .map_err(|e| format!("{e:?}"))
                        },
                    )
                })?;
                backend
                    .close_data_document(&doc)
                    .await
                    .map_err(|e| format!("{e:?}"))?;
                let intent = csv_transfers::CsvInspectionIntent::pinned(
                    std::sync::Arc::new(pin),
                    "Pinned stream_target".into(),
                    csv_transfers::CsvTarget {
                        schema: "public".into(),
                        table: "stream_copy".into(),
                    },
                    Default::default(),
                )
                .map_err(|e| e.to_string())?;
                postgres_import(&backend, &id_conn, intent, "Pinned stream_target")
                    .await
                    .map_err(|e| e.to_string())?;
            }
            if matches!(
                kind.as_str(),
                "postgres" | "postgres-direct" | "postgres-alternate"
            ) {
                let file =
                    tempfile::NamedTempFile::new_in(root.path()).map_err(|e| e.to_string())?;
                let mut profile = passfile_profile;
                profile.driver_options.passfile = Some(file.path().to_string_lossy().into_owned());
                let settings = DevelopmentEngineConnection::PostgreSQL(profile);
                backend
                    .save_engine_with_credentials(
                        Some(id_conn.clone()),
                        settings.clone(),
                        String::new(),
                        String::new(),
                        Default::default(),
                    )
                    .await?;
                let check = || {
                    backend.test_development_engine_connection(
                        Some(id_conn.clone()),
                        settings.clone(),
                        String::new(),
                    )
                };
                let secret = env::var("DBUNK_FIXTURE_SECRET").unwrap();
                std::fs::write(
                    file.path(),
                    format!("127.0.0.1:{port}:postgres:dbunk:{secret}\n"),
                )
                .map_err(|e| e.to_string())?;
                assert!(
                    matches!(check().await?, DevelopmentConnectionTest::Reachable { .. }),
                    "explicit password file"
                );
                std::fs::write(file.path(), "127.0.0.1:1:wrong:dbunk:unused\n")
                    .map_err(|e| e.to_string())?;
                assert!(!matches!(
                    check().await,
                    Ok(DevelopmentConnectionTest::Reachable { .. })
                ));
                std::fs::write(
                    file.path(),
                    format!("127.0.0.1:{port}:postgres:dbunk:{secret}\n"),
                )
                .map_err(|e| e.to_string())?;
                assert!(matches!(
                    backend
                        .health_check_development_connection(id_conn.clone())
                        .await?,
                    DevelopmentConnectionTest::Reachable { .. }
                ));
                file.close().map_err(|e| e.to_string())?;
                assert!(!matches!(
                    check().await,
                    Ok(DevelopmentConnectionTest::Reachable { .. })
                ));
            } else {
                assert!(matches!(
                    backend.health_check_development_connection(id_conn).await?,
                    DevelopmentConnectionTest::Reachable { .. }
                ));
            }
        }
        DevelopmentEngineConnection::SQLite(_) => unreachable!(),
    }
    backend.shutdown().await?;
    println!("{kind} passed");
    Ok(())
}

async fn exercise_seed(backend: &Backend, connection: &str) -> Result<(), String> {
    use table_seed::*;
    let attempt = TableSeedAttemptId::new();
    let intent = TableSeedIntent::new(
        TableSeedEndpoint {
            connection_id: connection.into(),
            schema: "dbunk".into(),
            table: "seed_route".into(),
        },
        3,
        Some(42),
        vec![TableSeedColumnSpec {
            column: "label".into(),
            source: TableSeedSource::Constant {
                value: "selected".into(),
            },
            null_rate: None,
            length: None,
        }],
    )
    .map_err(|e| format!("Seed request: {e:?}"))?;
    backend
        .begin_table_seed(attempt, intent)
        .map_err(|e| format!("Seed start: {e:?}"))?;
    let wait = || async {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let state = backend
                    .get_table_seed(attempt)
                    .map_err(|e| format!("Seed state: {e:?}"))?;
                if !matches!(
                    state.phase,
                    TableSeedPhase::Preparing
                        | TableSeedPhase::Running
                        | TableSeedPhase::Committing
                        | TableSeedPhase::Cancelling
                ) {
                    return Ok::<_, String>(state);
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| "Seed timed out")?
    };
    let ready = wait().await?;
    if ready.phase != TableSeedPhase::ReadyReview {
        return Err(format!(
            "Seed review: {:?} {:?}",
            ready.phase, ready.failure
        ));
    }
    let review = backend
        .review_table_seed(attempt)
        .map_err(|e| format!("Seed review: {e:?}"))?;
    if let TableSeedSubmission::NeedsConfirmation(c) = backend
        .start_table_seed(review)
        .map_err(|e| format!("Seed submit: {e:?}"))?
    {
        assert!(matches!(
            backend
                .confirm_table_seed(*c)
                .map_err(|e| format!("Seed confirmation: {e:?}"))?,
            TableSeedSubmission::Accepted(_)
        ));
    }
    let result = wait().await?;
    assert_eq!(
        result.outcome,
        TableSeedOutcome::Completed { rows: 3 },
        "{:?}",
        result.failure
    );
    Ok(())
}

fn verify_file_import(
    driver: grid_changes::Driver,
    namespace: &str,
    table: &str,
    path: &std::path::Path,
    rows: usize,
) -> Result<(), String> {
    let cancel = result_files::Cancellation::default();
    let review = grid_changes::FileImport::review(
        driver,
        namespace.into(),
        table.into(),
        path,
        false,
        "",
        &cancel,
    )?;
    assert_eq!(review.rows(), rows);
    assert_eq!(review.page(review.batches() - 1)?.last, rows as u64);
    let outcome = review.apply(&cancel)?;
    assert_eq!(outcome.applied, rows, "{outcome:?}");
    assert!(outcome.error.is_none() && !outcome.uncertain);
    Ok(())
}

fn conflict_on_last_page(
    driver: grid_changes::Driver,
    namespace: &str,
    table: &str,
) -> Result<(), String> {
    let tds = matches!(&driver, grid_changes::Driver::Remote(..));
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = root.path().join("rollback.csv");
    let mut body = String::from("id,label\n");
    for key in 100_000..101_000 {
        body.push_str(&format!("{key},first\n"));
    }
    body.push_str("100000,duplicate\n");
    std::fs::write(&path, body).map_err(|e| e.to_string())?;
    tokio::task::block_in_place(|| {
        let cancel = result_files::Cancellation::default();
        let review = grid_changes::FileImport::review(
            driver,
            namespace.into(),
            table.into(),
            &path,
            false,
            "",
            &cancel,
        )?;
        assert!(review.atomic());
        assert_eq!(review.batches(), 2);
        if tds {
            let first = review.page(0)?.sql;
            let last = review.page(1)?.sql;
            assert!(first.contains("BEGIN TRANSACTION") && !first.contains("COMMIT TRANSACTION"));
            assert!(last.contains("COMMIT TRANSACTION") && !last.contains("BEGIN TRANSACTION"));
        }
        let outcome =
            review.apply_with_progress(&cancel, |_| panic!("Published rows before COMMIT"))?;
        assert!(
            outcome.applied == 0
                && !outcome.uncertain
                && outcome
                    .error
                    .as_ref()
                    .is_some_and(|e| e.contains("rolled back")),
            "{outcome:?}"
        );
        Ok(())
    })
}

fn import_generated(
    driver: grid_changes::Driver,
    namespace: &str,
    table: &str,
    rows: usize,
) -> Result<(), String> {
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let (format, name) = match &driver {
        grid_changes::Driver::MySql(..) => (table_stream::Format::Parquet, "stream.parquet"),
        grid_changes::Driver::ClickHouse(..) => (table_stream::Format::Xml, "stream.xml.gz"),
        grid_changes::Driver::SQLite(..) => (table_stream::Format::Xlsx, "stream.xlsx"),
        grid_changes::Driver::Remote(..) => (table_stream::Format::Json, "stream.json.gz"),
    };
    let path = root.path().join(name);
    tokio::task::block_in_place(|| {
        let published = table_stream::export(
            &tokio::runtime::Handle::current(),
            &path,
            format,
            name.ends_with(".gz"),
            &result_files::Cancellation::default(),
            |sink| async move {
                let mut output = sink.start(vec!["id".into(), "label".into()])?;
                for i in 0..rows {
                    output
                        .push(vec![Some((i + 100_000).to_string()), Some("stream".into())])
                        .await?;
                }
                output.finish().await
            },
        )?;
        assert_eq!(published.rows, rows as u64);
        verify_file_import(driver, namespace, table, &path, rows)
    })
}

fn migration(source: Snapshot, target: Snapshot) -> Result<String, String> {
    let diff = structure_diff::compare(&source, &target)?;
    let script = diff
        .migration
        .ok_or("No migration drafted for the missing nullable column")?;
    assert!(
        script.contains("label")
            && script.starts_with("ALTER TABLE ")
            && script.matches(';').count() == 1
    );
    Ok(script)
}

async fn remote_ddl(session: &RemoteSession, sql: &str) -> Result<(), String> {
    let QueryOutcome::NeedsConfirmation(_, review) = session.query(sql, None, &id()).await? else {
        return Err("Missing DDL confirmation".into());
    };
    session.query(sql, Some(review), &id()).await?;
    Ok(())
}

async fn verify_redis_name(session: &RedisSession) -> Result<(), String> {
    let response = session
        .run(vec![b"CLIENT".to_vec(), b"GETNAME".to_vec()], false)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        matches!(&response,RedisConsoleOutcome::Reply{value:RedisValue::Text(name),truncated:false,..} if name=="dbunk-redis-probe"),
        "{response:?}"
    );
    Ok(())
}

async fn binary_keys(session: &RedisSession, kind: &str) -> Result<(), String> {
    async fn run(session: &RedisSession, args: &[&[u8]]) -> Result<(), String> {
        let result = session
            .run(args.iter().map(|s| s.to_vec()).collect(), true)
            .await
            .map_err(|e| e.to_string())?;
        match result {
            RedisConsoleOutcome::Reply {
                value: RedisValue::Error(message),
                ..
            } => Err(message),
            RedisConsoleOutcome::Reply {
                truncated: false, ..
            } => Ok(()),
            _ => Err("Binary Redis fixture command failed".into()),
        }
    }
    if matches!(kind, "redis" | "redis-unix") {
        let info = session
            .run(vec![b"CLIENT".to_vec(), b"INFO".to_vec()], false)
            .await
            .map_err(|e| e.to_string())?;
        let expected = if kind == "redis-unix" {
            "resp=2"
        } else {
            "resp=3"
        };
        assert!(
            matches!(info, RedisConsoleOutcome::Reply{value: RedisValue::Text(ref line) | RedisValue::Status(ref line),..}
            if line.split_ascii_whitespace().any(|part|part == expected)),
            "Unexpected client protocol"
        );
    }
    let binary = &b"item:\xff\x00"[..];
    let literal = &br"item:\xff\x00"[..];
    let fixtures = [(binary, "raw"), (literal, "literal"), (b"", "empty")];
    for (key, text) in fixtures {
        run(session, &[b"SET", key, text.as_bytes()]).await?;
    }
    let mut cursor = None;
    let mut found = Vec::new();
    loop {
        let page = session
            .scan(0, cursor, "*")
            .await
            .map_err(|e| e.to_string())?;
        found.extend(page.keys.into_iter().map(|entry| entry.name));
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    if kind == "redis" {
        run(session, &[b"SELECT", b"2"]).await?;
        run(session, &[b"SET", binary, b"second"]).await?;
        let page = session
            .inspect_bytes(2, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert!(
            matches!(page.value,RedisKeyValue::String{value:RedisValue::Text(v),..} if v=="second")
        );
        run(session, &[b"DEL", binary]).await?;
        run(session, &[b"SELECT", b"0"]).await?;
    }
    for (key, expected) in fixtures {
        assert!(found.iter().any(|name| name == key));
        let page = session
            .inspect_bytes(0, key)
            .await
            .map_err(|e| e.to_string())?;
        assert!(
            matches!(page.value,RedisKeyValue::String{value:RedisValue::Text(v),..} if v==expected)
        );
        run(session, &[b"DEL", key]).await?;
    }
    // A binary key exercises exactly the same guarded path on cluster,
    // Sentinel, verified TLS, TCP and Unix sockets. Leave no extra keys.
    for (args, original, replacement) in [
        (vec![&b"SET"[..], binary, b"\xff\x00"], "0xff00", "0x0012"),
        (vec![b"HSET", binary, b"\x80", b"before"], "before", "after"),
        (
            vec![b"RPUSH", binary, b"first", b"second"],
            "first",
            "replaced",
        ),
        (vec![b"SADD", binary, b"old"], "old", "new"),
        (vec![b"ZADD", binary, b"1.25", b"\x80"], "1.25", "-4.75"),
    ] {
        run(session, &args).await?;
        run(session, &[b"PEXPIRE", binary, b"240000"]).await?;
        let expiry = || session.run(vec![b"PEXPIRETIME".to_vec(), binary.to_vec()], false);
        let before = expiry().await.map_err(|e| e.to_string())?;
        let mut inspected = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(inspected.entry(0).unwrap().1, original);
        // Public display rows cannot redirect or authorize the write.
        inspected.value = RedisKeyValue::Missing;
        let review = || {
            session
                .review_entry(&inspected, 0, replacement.into())
                .map_err(|e| e.to_string())
        };
        let (first, stale) = (review()?, review()?);
        if kind.ends_with("-watch") && args[0] == b"SADD" {
            assert!(session.apply_entry(first).await.is_err());
            assert_eq!(
                session
                    .inspect_bytes(0, binary)
                    .await
                    .map_err(|e| e.to_string())?
                    .entry(0)
                    .unwrap()
                    .1,
                original
            );
            run(session, &[b"DEL", binary]).await?;
            continue;
        }
        assert!(first.command().contains(r#""item:\xff\x00""#));
        session
            .apply_entry(first)
            .await
            .map_err(|e| e.to_string())?;
        assert!(matches!(
            session.apply_entry(stale).await,
            Err(RedisSessionError::Failed(_))
        ));
        let current = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(current.entry(0).unwrap().1, replacement);
        let after = expiry().await.map_err(|e| e.to_string())?;
        assert!(
            matches!((before,after),(RedisConsoleOutcome::Reply{value:RedisValue::Int(a),..},RedisConsoleOutcome::Reply{value:RedisValue::Int(b),..}) if a>0 && a==b)
        );
        run(session, &[b"DEL", binary]).await?;
    }
    if matches!(kind, "redis" | "redis-unix") {
        for (tail, binary_value) in [("🌊x".as_bytes(), false), (&[0xff, 0x00, 0x01][..], true)] {
            let script = b"return redis.call('SET',KEYS[1],string.rep('a',65535)..ARGV[1])";
            run(session, &[b"EVAL", script, b"1", binary, tail]).await?;
            let first = session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?;
            assert!(first.entry(0).is_none());
            let rest = session
                .inspect_page(first.next_page.as_ref().unwrap())
                .await
                .map_err(|e| e.to_string())?;
            assert!(rest.next_page.is_none() && rest.entry(0).is_none());
            if binary_value {
                assert_eq!(rest.offset, 65536);
                assert!(
                    matches!(rest.value,RedisKeyValue::String {value:RedisValue::Bytes(ref s), ..} if s=="0x0001")
                );
            } else {
                assert_eq!(rest.offset, 65535);
                assert!(
                    matches!(rest.value,RedisKeyValue::String {value:RedisValue::Text(ref s), ..} if s=="🌊x")
                );
            }
            run(session, &[b"DEL", binary]).await?;
        }
        let mut list = vec![b"RPUSH".as_slice(), binary];
        list.extend(std::iter::repeat_n(b"old".as_slice(), 225));
        run(session, &list).await?;
        let page = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert!(page.truncated);
        let review = session
            .review_entry(&page, 199, "new".into())
            .map_err(|e| e.to_string())?;
        session
            .apply_entry(review)
            .await
            .map_err(|e| e.to_string())?;
        let after = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(after.entry(199).unwrap().1, "new");
        assert!(after.entry(200).is_none());
        assert_eq!(after.length, Some(225));
        let token = after.next_page.unwrap();
        let second = session
            .inspect_page(&token)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(second.offset, 200);
        assert!(second.next_page.is_none());
        let reviewed = session
            .review_entry(&second, 0, "second page".into())
            .map_err(|e| e.to_string())?;
        assert!(reviewed.command().ends_with(r#"200 "second page""#));
        session
            .apply_entry(reviewed)
            .await
            .map_err(|e| e.to_string())?;
        let changed = session
            .inspect_page(&token)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(changed.entry(0).unwrap().1, "second page");
        let first = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(first.entry(0).unwrap().1, "old");
        run(session, &[b"DEL", binary]).await?;
        run(session, &[b"SET", binary, b"changed type"]).await?;
        assert!(matches!(
            session.inspect_page(&token).await,
            Err(RedisSessionError::Failed(_))
        ));
        run(session, &[b"DEL", binary]).await?;

        for make in [
            "redis.call('HSET',KEYS[1],i,i)",
            "redis.call('SADD',KEYS[1],i)",
            "redis.call('ZADD',KEYS[1],i,i)",
            "redis.call('XADD',KEYS[1],i..'-0','n',i)",
        ] {
            let script = format!("for i=1,405 do {make} end return 1");
            run(session, &[b"EVAL", script.as_bytes(), b"1", binary]).await?;
            let mut page = session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?;
            let mut seen = std::collections::BTreeSet::new();
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages <= 10);
                let mut add = |value: &RedisValue| {
                    let RedisValue::Text(item) = value else {
                        panic!("expected text")
                    };
                    seen.insert(item.parse::<usize>().unwrap());
                };
                match &page.value {
                    RedisKeyValue::Set(values) => values.iter().for_each(&mut add),
                    RedisKeyValue::Hash(entries) => entries.iter().for_each(|(v, _)| add(v)),
                    RedisKeyValue::SortedSet(entries) => entries.iter().for_each(|(v, _)| add(v)),
                    RedisKeyValue::Stream(rows) => {
                        rows.iter().for_each(|(_, fields)| add(&fields[0].1))
                    }
                    _ => panic!("expected a collection"),
                }
                let Some(token) = page.next_page else { break };
                page = session
                    .inspect_page(&token)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            assert_eq!(
                seen.into_iter().collect::<Vec<_>>(),
                (1..=405).collect::<Vec<_>>()
            );
            run(session, &[b"DEL", binary]).await?;
        }
        // The original value still matches after the prepend. Length also
        // has to match, or the edit could land on another occurrence.
        for (initial, concurrent) in [
            (
                vec![&b"RPUSH"[..], binary, b"same"],
                vec![&b"LPUSH"[..], binary, b"same"],
            ),
            (vec![b"SADD", binary, b"old"], vec![b"SADD", binary, b"new"]),
            (vec![b"SET", binary, b"old"], vec![b"DEL", binary]),
        ] {
            run(session, &initial).await?;
            let original = session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?;
            let review = session
                .review_entry(&original, 0, "new".into())
                .map_err(|e| e.to_string())?;
            run(session, &concurrent).await?;
            let changed = session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?;
            assert!(matches!(
                session.apply_entry(review).await,
                Err(RedisSessionError::Failed(_))
            ));
            let after = session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(after.value, changed.value);
            run(session, &[b"DEL", binary]).await?;
        }
    }
    if matches!(kind, "redis-json" | "redis8" | "redis8-watch") {
        run(session, &[b"HSET", binary, b"f", b"protected"]).await?;
        let saved = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        let review = session
            .review_entry(&saved, 0, "overwrite".into())
            .map_err(|e| e.to_string())?;
        // A concurrent writer adds an expiry after the review.
        run(
            session,
            &[b"HEXPIRE", binary, b"240", b"FIELDS", b"1", b"f"],
        )
        .await?;
        let deadline = || {
            session.run(
                [b"HPEXPIRETIME".as_slice(), binary, b"FIELDS", b"1", b"f"]
                    .into_iter()
                    .map(<[u8]>::to_vec)
                    .collect(),
                false,
            )
        };
        let get_expiry = |reply| match reply {
            Ok(RedisConsoleOutcome::Reply {
                value: RedisValue::Array(items),
                ..
            }) => match items.as_slice() {
                [RedisValue::Int(n)] if *n > 0 => Ok(*n),
                _ => Err("Expected one field expiry"),
            },
            _ => Err("Could not read field expiry"),
        };
        let before = get_expiry(deadline().await)?;
        let result = session.apply_entry(review).await;
        let expected = if kind.starts_with("redis8") {
            result.map_err(|e| e.to_string())?;
            "overwrite"
        } else {
            assert!(
                matches!(result,Err(RedisSessionError::Failed(reason)) if reason.contains("expiry"))
            );
            "protected"
        };
        let check = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(check.entry(0).unwrap().1, expected);
        assert_eq!(get_expiry(deadline().await)?, before);
        run(session, &[b"DEL", binary]).await?;
    }
    if kind.ends_with("-watch") {
        run(session, &[b"XADD", binary, b"*", b"k", b"before"]).await?;
        let stream = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        let review =
            || session.review_module(&stream, r#"[["field","x"],["field","y"]]"#.into(), None);
        let first = review().await.map_err(|e| e.to_string())?;
        let stale = review().await.map_err(|e| e.to_string())?;
        assert!(session
            .apply_module_with_id(first)
            .await
            .map_err(|e| e.to_string())?
            .is_some());
        assert!(matches!(
            session.apply_module(stale).await,
            Err(RedisSessionError::Failed(_))
        ));
        assert_eq!(
            session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?
                .length,
            Some(2)
        );
        run(session, &[b"DEL", binary]).await?;
    }
    if kind == "redis-json" {
        run(session, &[b"JSON.SET", binary, b"$", br#"{"n":1}"#]).await?;
        run(session, &[b"SET", literal, b"keep"]).await?;
        let doc = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        let RedisKeyValue::Json(doc) = doc.value else {
            return Err("Missing binary document".into());
        };
        let edit = session
            .review_json(&doc, r#"{"n":2}"#.into())
            .map_err(|e| e.to_string())?;
        session.apply_json(edit).await.map_err(|e| e.to_string())?;
        let doc = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        assert!(matches!(doc.value,RedisKeyValue::Json(ref d) if d.text()==r#"{"n":2}"#));
        run(session, &[b"DEL", binary]).await?;
        run(session, &[b"XADD", binary, b"*", b"k", b"a"]).await?;
        let stream = session
            .inspect_bytes(0, binary)
            .await
            .map_err(|e| e.to_string())?;
        let review = session
            .review_module(&stream, r#"[["k","b"]]"#.into(), None)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(review.command(), r#"XADD "item:\xff\x00" NOMKSTREAM * k b"#);
        session
            .apply_module(review)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(
            session
                .inspect_bytes(0, binary)
                .await
                .map_err(|e| e.to_string())?
                .length,
            Some(2)
        );
        let unmodified = session
            .inspect_bytes(0, literal)
            .await
            .map_err(|e| e.to_string())?;
        assert!(
            matches!(unmodified.value,RedisKeyValue::String{value:RedisValue::Text(v),..} if v=="keep")
        );
        run(session, &[b"DEL", binary, literal]).await?;
    }
    Ok(())
}

async fn exercise_redis_json(session: &RedisSession) -> Result<(), String> {
    async fn command(session: &RedisSession, args: &[&str]) -> Result<RedisValue, String> {
        let result = session
            .run(args.iter().map(|a| a.as_bytes().to_vec()).collect(), true)
            .await
            .map_err(|e| e.to_string())?;
        match result {
            RedisConsoleOutcome::Reply {
                value,
                truncated: false,
                ..
            } => Ok(value),
            other => Err(format!("Unexpected RedisJSON fixture reply: {other:?}")),
        }
    }
    command(
        session,
        &[
            "FT.CREATE",
            "products",
            "ON",
            "HASH",
            "PREFIX",
            "1",
            "product:",
            "SCHEMA",
            "title",
            "TEXT",
            "score",
            "NUMERIC",
            "SORTABLE",
        ],
    )
    .await?;
    for (key, score) in [("product:b", "2"), ("product:a", "1")] {
        command(session, &["HSET", key, "title", "red", "score", score]).await?;
    }
    command(session, &["FT._LIST"]).await?;
    command(session, &["FT.INFO", "products"]).await?;
    for (offset, name) in [("0", "product:a"), ("1", "product:b")] {
        let args = [
            "FT.SEARCH",
            "products",
            "@title:$term",
            "NOCONTENT",
            "SORTBY",
            "score",
            "ASC",
            "LIMIT",
            offset,
            "1",
            "PARAMS",
            "2",
            "term",
            "red",
            "DIALECT",
            "2",
        ];
        let page = command(session, &args).await?;
        assert_eq!(
            page,
            RedisValue::Array(vec![RedisValue::Int(2), RedisValue::Text(name.into())])
        );
    }
    assert!(command(
        session,
        &[
            "FT.SEARCH",
            "products",
            "*",
            "NOCONTENT",
            "LIMIT",
            "0",
            "201"
        ]
    )
    .await
    .is_err());
    let pipeline = "FT.AGGREGATE products @title:$term TIMEOUT 2000 GROUPBY 0 REDUCE COUNT 0 AS n REDUCE SUM 1 @score AS points LIMIT 0 1 PARAMS 2 term red DIALECT 2";
    let summary = command(session, &pipeline.split_whitespace().collect::<Vec<_>>()).await?;
    let RedisValue::Array(rows) = summary else {
        return Err("Expected grouped Redis results".into());
    };
    let [RedisValue::Array(row)] = rows.as_slice() else {
        return Err(format!("Unexpected Redis groups {rows:?}"));
    };
    for (name, expected) in [("n", "2"), ("points", "3")] {
        assert!(
            row.as_chunks::<2>().0.iter().any(|pair| *pair
                == [
                    RedisValue::Text(name.into()),
                    RedisValue::Text(expected.into())
                ]),
            "Unexpected summary {row:?}"
        );
    }
    command(session, &["FT.SUGADD", "products-autocomplete", "red", "1"]).await?;
    assert_eq!(
        command(session, &["FT.SUGLEN", "products-autocomplete"]).await?,
        RedisValue::Int(1)
    );
    let suggestions = command(
        session,
        &[
            "FT.SUGGET",
            "products-autocomplete",
            "re",
            "WITHSCORES",
            "MAX",
            "3",
        ],
    )
    .await?;
    assert!(
        matches!(suggestions, RedisValue::Array(ref words) if words.first() == Some(&RedisValue::Text("red".into())))
    );
    async fn document(session: &RedisSession) -> Result<RedisJsonDocument, String> {
        let inspection = session
            .inspect(0, "profile".into())
            .await
            .map_err(|e| e.to_string())?;
        match inspection.value {
            RedisKeyValue::Json(doc) => Ok(doc),
            value => Err(format!("Unexpected JSON key: {value:?}")),
        }
    }
    command(session, &["JSON.SET", "profile", "$", r#"{"name":"one"}"#]).await?;
    assert!(
        matches!(command(session,&["JSON.DEBUG", "MEMORY", "profile"]).await?, RedisValue::Int(bytes) if bytes > 0)
    );
    command(session, &["PEXPIRE", "profile", "120000"]).await?;
    let expires = command(session, &["PEXPIRETIME", "profile"]).await?;
    assert!(matches!(expires,RedisValue::Int(t) if t>0));
    let before = document(session).await?;
    let change = session
        .review_json(&before, r#"{"name":"two"}"#.into())
        .map_err(|e| e.to_string())?;
    session
        .apply_json(change)
        .await
        .map_err(|e| e.to_string())?;
    let next = document(session).await?;
    assert_eq!(next.text(), r#"{"name":"two"}"#);
    assert_eq!(
        command(session, &["PEXPIRETIME", "profile"]).await?,
        expires
    );
    let stale = session
        .review_json(&next, r#"{"name":"stale"}"#.into())
        .map_err(|e| e.to_string())?;
    command(
        session,
        &["JSON.SET", "profile", "$", r#"{"name":"three"}"#],
    )
    .await?;
    assert!(session.apply_json(stale).await.is_err());
    assert_eq!(document(session).await?.text(), r#"{"name":"three"}"#);
    for args in [
        &["TS.ADD", "metrics", "10", "2"][..],
        &["TS.ADD", "metrics", "11", "3"],
        &["BF.ADD", "seen", "alice"],
        &["CMS.INITBYDIM", "hits", "100", "5"],
        &["CMS.INCRBY", "hits", "alice", "2"],
    ] {
        let reply = command(session, args).await?;
        assert!(!matches!(reply, RedisValue::Error(_)), "{reply:?}");
    }
    command(session, &["PEXPIRE", "metrics", "120000"]).await?;
    let ttl = command(session, &["PEXPIRETIME", "metrics"]).await?;
    let points = session
        .inspect(0, "metrics".into())
        .await
        .map_err(|e| e.to_string())?;
    let edit = session
        .review_sample(&points, 0, "4.5".into())
        .map_err(|e| e.to_string())?;
    assert_eq!(edit.timestamp(), 11);
    let stale = session
        .review_sample(&points, 0, "5".into())
        .map_err(|e| e.to_string())?;
    session
        .apply_sample(edit)
        .await
        .map_err(|e| e.to_string())?;
    assert!(session.apply_sample(stale).await.is_err());
    assert_eq!(command(session, &["PEXPIRETIME", "metrics"]).await?, ttl);
    let points = session
        .inspect(0, "metrics".into())
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(points.sample(0), Some((11, "4.5")));
    let deleted = session
        .review_sample(&points, 1, "1".into())
        .map_err(|e| e.to_string())?;
    command(session, &["TS.DEL", "metrics", "10", "10"]).await?;
    assert!(session.apply_sample(deleted).await.is_err());
    for key in ["metrics", "seen", "hits"] {
        let inspection = session
            .inspect(0, key.into())
            .await
            .map_err(|e| e.to_string())?;
        let RedisKeyValue::Module(fields) = inspection.value else {
            return Err(format!("Missing module preview for {key}"));
        };
        assert!(!fields.is_empty());
        match key {
            "metrics" => {
                assert_eq!(fields.len(), 1);
                assert_eq!(fields[0].0, RedisValue::Int(11));
            }
            "hits" => assert!(fields.iter().any(|(_, v)| *v == RedisValue::Int(2))),
            _ => assert!(fields.iter().any(|(_, v)| *v == RedisValue::Int(1))),
        }
    }
    for args in [
        &["CF.RESERVE", "cuckoo", "100"][..],
        &["TOPK.RESERVE", "leaders", "5"],
        &["TOPK.ADD", "leaders", "alice"],
        &["TDIGEST.CREATE", "latencies"],
    ] {
        let reply = command(session, args).await?;
        assert!(!matches!(reply, RedisValue::Error(_)), "{reply:?}");
    }
    for (key, value, amount) in [
        ("seen", "bob", None),
        ("cuckoo", "bob", None),
        ("hits", "alice", Some(3)),
        ("leaders", "alice", Some(3)),
        ("latencies", "4.25", None),
    ] {
        let current = session
            .inspect(0, key.into())
            .await
            .map_err(|e| e.to_string())?;
        let review = session
            .review_module(&current, value.into(), amount)
            .await
            .map_err(|e| format!("{key} review: {e}"))?;
        assert!(!review.command().is_empty());
        session
            .apply_module(review)
            .await
            .map_err(|e| format!("{key} apply: {e}"))?;
        if matches!(key, "seen" | "cuckoo") {
            let updated = session
                .inspect(0, key.into())
                .await
                .map_err(|e| e.to_string())?;
            assert!(session
                .review_module(&updated, value.into(), None)
                .await
                .is_err());
        }
    }
    assert_eq!(
        command(session, &["CMS.QUERY", "hits", "alice"]).await?,
        RedisValue::Array(vec![RedisValue::Int(5)])
    );
    assert_eq!(
        command(session, &["TOPK.COUNT", "leaders", "alice"]).await?,
        RedisValue::Array(vec![RedisValue::Int(4)])
    );
    assert_eq!(
        command(session, &["TDIGEST.MIN", "latencies"]).await?,
        RedisValue::Text("4.25".into())
    );
    command(session, &["TOPK.RESERVE", "small", "1", "100", "5", "0.9"]).await?;
    command(session, &["TOPK.ADD", "small", "old"]).await?;
    command(session, &["EXPIRE", "small", "300"]).await?;
    let deadline = command(session, &["PEXPIRETIME", "small"]).await?;
    let view = session
        .inspect(0, "small".into())
        .await
        .map_err(|e| e.to_string())?;
    let review = session
        .review_module(&view, "new".into(), Some(10))
        .await
        .map_err(|e| e.to_string())?;
    assert!(review.may_displace());
    let stale = session
        .review_module(&view, "new".into(), Some(10))
        .await
        .map_err(|e| e.to_string())?;
    session
        .apply_module(review)
        .await
        .map_err(|e| e.to_string())?;
    assert!(session.apply_module(stale).await.is_err());
    assert_eq!(command(session, &["PEXPIRETIME", "small"]).await?, deadline);
    assert_eq!(
        command(session, &["TOPK.QUERY", "small", "new", "old"]).await?,
        RedisValue::Array(vec![
            RedisValue::Text("true".into()),
            RedisValue::Text("false".into())
        ])
    );
    let refreshed = session
        .inspect(0, "small".into())
        .await
        .map_err(|e| e.to_string())?;
    let changed_expiry = session
        .review_module(&refreshed, "third".into(), Some(11))
        .await
        .map_err(|e| e.to_string())?;
    command(session, &["EXPIRE", "small", "600"]).await?;
    assert!(session.apply_module(changed_expiry).await.is_err());
    let filter = session
        .inspect(0, "seen".into())
        .await
        .map_err(|e| e.to_string())?;
    let stale = session
        .review_module(&filter, "carol".into(), None)
        .await
        .map_err(|e| e.to_string())?;
    command(session, &["DEL", "seen"]).await?;
    assert!(session.apply_module(stale).await.is_err());
    assert_eq!(
        command(session, &["EXISTS", "seen"]).await?,
        RedisValue::Int(0)
    );
    command(session, &["XADD", "events", "*", "k", "seed"]).await?;
    command(session, &["PEXPIRE", "events", "300000"]).await?;
    let expiry = command(session, &["PEXPIRETIME", "events"]).await?;
    let event = session
        .inspect(0, "events".into())
        .await
        .map_err(|e| e.to_string())?;
    let pairs = r#"[["kind","paid"],["tag","one"],["tag","two"]]"#;
    let review = session
        .review_module(&event, pairs.into(), None)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(
        review.command(),
        "XADD events NOMKSTREAM * kind paid tag one tag two"
    );
    let stale = session
        .review_module(&event, pairs.into(), None)
        .await
        .map_err(|e| e.to_string())?;
    let entry = session
        .apply_module_with_id(review)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Missing generated ID")?;
    assert!(session.apply_module(stale).await.is_err());
    assert_eq!(
        command(session, &["XLEN", "events"]).await?,
        RedisValue::Int(2)
    );
    assert_eq!(command(session, &["PEXPIRETIME", "events"]).await?, expiry);
    let fields = ["kind", "paid", "tag", "one", "tag", "two"]
        .into_iter()
        .map(|s| RedisValue::Text(s.into()))
        .collect();
    assert_eq!(
        command(session, &["XRANGE", "events", &entry, &entry]).await?,
        RedisValue::Array(vec![RedisValue::Array(vec![
            RedisValue::Text(entry),
            RedisValue::Array(fields)
        ])])
    );
    let series = session
        .inspect(0, "metrics".into())
        .await
        .map_err(|e| e.to_string())?;
    let append = session
        .review_append(&series, 12, "9.125".into())
        .await
        .map_err(|e| e.to_string())?;
    session
        .apply_module(append)
        .await
        .map_err(|e| e.to_string())?;
    let series = session
        .inspect(0, "metrics".into())
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(series.sample(0), Some((12, "9.125")));
    assert_eq!(command(session, &["PEXPIRETIME", "metrics"]).await?, ttl);
    for args in [
        &[
            "TS.CREATE",
            "bounded",
            "RETENTION",
            "100",
            "DUPLICATE_POLICY",
            "LAST",
            "IGNORE",
            "5",
            "0.25",
        ][..],
        &["TS.ADD", "bounded", "10", "1"],
    ] {
        let reply = command(session, args).await?;
        assert!(!matches!(reply, RedisValue::Error(_)), "{reply:?}");
    }
    let current = session
        .inspect(0, "bounded".into())
        .await
        .map_err(|e| e.to_string())?;
    for (at, value) in [(13, "1.1"), (111, "2")] {
        assert!(session
            .review_append(&current, at, value.into())
            .await
            .is_err());
    }
    let append = session
        .review_append(&current, 13, "2".into())
        .await
        .map_err(|e| format!("Retention check: {e}"))?;
    session
        .apply_module(append)
        .await
        .map_err(|e| e.to_string())?;
    let current = session
        .inspect(0, "bounded".into())
        .await
        .map_err(|e| e.to_string())?;
    let insert = session
        .review_insert_sample(&current, 11, "1.75".into())
        .await
        .map_err(|e| format!("Backfill: {e}"))?;
    let stale = session
        .review_insert_sample(&current, 11, "1.85".into())
        .await
        .map_err(|e| e.to_string())?;
    session
        .apply_module(insert)
        .await
        .map_err(|e| e.to_string())?;
    assert!(session.apply_module(stale).await.is_err());
    let current = session
        .inspect(0, "bounded".into())
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(current.sample(0), Some((13, "2")));
    assert_eq!(current.sample(1), Some((11, "1.75")));
    assert_eq!(current.sample(2), Some((10, "1")));
    assert!(session
        .review_insert_sample(&current, 11, "9".into())
        .await
        .is_err());
    Ok(())
}

fn stream_fixture<F: std::future::Future<Output = Result<(), String>>>(
    encrypted: bool,
    produce: impl FnOnce(table_stream::Sink) -> F,
) -> Result<table_stream::Published, String> {
    let root = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = root.path().join("export.csv");
    let file = tokio::task::block_in_place(|| {
        table_stream::export(
            &tokio::runtime::Handle::current(),
            &path,
            table_stream::Format::Csv,
            false,
            &result_files::Cancellation::default(),
            produce,
        )
    })?;
    let content = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    assert_eq!(file.bytes, content.len() as u64);
    assert_eq!(content.lines().count() as u64, file.rows + 1);
    if encrypted {
        assert_eq!(content.lines().next(), Some(r#""id","secret","quantity""#));
        assert!(content
            .lines()
            .any(|line| line == r#""1","fixture π","42""#));
        assert!(content.lines().any(|line| line == r#""2","second","77""#));
    } else {
        assert_eq!(content.lines().next(), Some(r#""id","label""#));
        if file.rows == 2 {
            assert!(content.contains("雪"));
        }
    }
    Ok(file)
}

async fn exercise_partition_batch(session: &RemoteSession) -> Result<(), String> {
    remote_ddl(session, "CREATE TABLE dbunk.partition_edits(tenant text, bucket int, id int, label text, PRIMARY KEY ((tenant,bucket),id))").await?;
    let review = |ids: &[i32]| {
        session.review_rows(RowsChange {
            epoch: session.data_epoch().unwrap(),
            database: "dbunk".into(),
            table: "partition_edits".into(),
            columns: ["id", "tenant", "label", "bucket"]
                .map(str::to_string)
                .to_vec(),
            rows: ids
                .iter()
                .map(|id| {
                    vec![
                        Some(id.to_string()),
                        Some("west".into()),
                        Some("same;value".into()),
                        Some("7".into()),
                    ]
                })
                .collect(),
            action: RowsAction::Insert,
        })
    };
    let initial = review(&[1, 2, 3]).await?;
    assert!(initial.partition_batch());
    let result = session.apply_rows(initial, &id()).await?;
    assert_eq!(result.applied, 3, "{result:?}");
    let conflict = review(&[4, 1, 2, 3]).await?;
    let result = session.apply_rows(conflict, &id()).await?;
    assert!(
        result.applied == 0 && !result.uncertain && result.error.is_some(),
        "{result:?}"
    );
    let page = session
        .browse("dbunk", "partition_edits", None, 0, 10, &id())
        .await?;
    assert_eq!(page.rows.len(), 3);
    Ok(())
}

async fn exercise_collections(session: &RemoteSession) -> Result<(), String> {
    for sql in [
        "CREATE TYPE dbunk.profile (name text, scores frozen<list<int>>)".into(),
        "CREATE TABLE dbunk.collections_probe (id int PRIMARY KEY, marker text, flags set<int>, scores map<text,bigint>, frozen_tags frozen<list<text>>, p frozen<profile>, pair frozen<tuple<text,bigint>>, amounts map<text,frozen<list<decimal>>> )".into(),
        schema::statement("Cassandra", "dbunk", "collections_probe", schema::Change::AddColumn, "tags", "list<text>")?,
        "INSERT INTO dbunk.collections_probe (id,marker,tags,flags,scores,frozen_tags) VALUES (1,'live',['a','O''Neil'],{1,3},{'x':9007199254740993},['old'])".into()
    ] {
        let QueryOutcome::NeedsConfirmation(_, review) = session.query(&sql, None, &id()).await? else {return Err("Missing schema review".into())};
        session.query(&sql,Some(review),&id()).await?;
    }
    let page = session
        .browse("dbunk", "collections_probe", None, 0, 10, &id())
        .await?;
    let index = |name: &str| page.columns.iter().position(|c| c.name == name).unwrap();
    let plan = || RowsChange {
        database: "dbunk".into(),
        table: "collections_probe".into(),
        epoch: session.data_epoch().unwrap(),
        columns: page.columns.iter().map(|c| c.name.clone()).collect(),
        rows: page.rows.clone(),
        action: RowsAction::Update {
            values: vec![
                (index("tags"), Some(r#"["new","O'Neil"]"#.into())),
                (index("flags"), Some("[2,4]".into())),
                (index("scores"), Some(r#"{"x":9007199254740995}"#.into())),
                (index("frozen_tags"), Some(r#"["next"]"#.into())),
                (
                    index("p"),
                    Some(r#"{"scores":[1,2],"name":"O'Neil"}"#.into()),
                ),
                (index("pair"), Some("[null,9007199254740993]".into())),
                (
                    index("amounts"),
                    Some(r#"{"x":["123.4500","-0.005"]}"#.into()),
                ),
            ],
        },
    };
    for n in [1, 0] {
        let review = session.review_rows(plan()).await?;
        let result = session.apply_rows(review, &id()).await?;
        assert_eq!(result.applied, n, "{result:?}");
        assert!(!result.uncertain);
    }
    let next = session
        .browse("dbunk", "collections_probe", None, 0, 10, &id())
        .await?;
    for (name, expected) in [
        ("pair", "9007199254740993"),
        ("amounts", "123.4500"),
        ("p", "Neil"),
    ] {
        assert!(
            next.rows[0][index(name)]
                .as_deref()
                .is_some_and(|value| value.contains(expected)),
            "{name} mismatch"
        );
    }
    assert!(next.rows[0][index("scores")]
        .as_deref()
        .unwrap()
        .contains("9007199254740995"));
    Ok(())
}

async fn exercise_complex_keys(session: &RemoteSession) -> Result<(), String> {
    for sql in [
        "CREATE TYPE dbunk.loc (city text, zip int)",
        "CREATE TABLE dbunk.complex (tenant frozen<loc>, tag frozen<tuple<int,text>>, note text, PRIMARY KEY (tenant, tag))",
        "CREATE TABLE dbunk.buckets (p frozen<map<text,int>>, c frozen<set<int>>, note text, PRIMARY KEY (p,c))",
    ] {remote_ddl(session,sql).await?;}
    for (table, a, b, key1, key2) in [
        (
            "complex",
            "tenant",
            "tag",
            r#"{"zip":42,"city":"O'Brien"}"#,
            r#"[7,"north"]"#,
        ),
        ("buckets", "p", "c", r#"{"b":2,"a":1}"#, "[10,2]"),
    ] {
        let input = |rows| RowsChange {
            database: "dbunk".into(),
            table: table.into(),
            epoch: session.data_epoch().unwrap(),
            columns: vec![a.into(), b.into(), "note".into()],
            rows,
            action: RowsAction::Insert,
        };
        let row = vec![
            Some(key1.to_owned()),
            Some(key2.to_owned()),
            Some("hello".to_owned()),
        ];
        if table == "buckets" {
            let other = vec![
                Some(r#"{"a":1,"b":2}"#.into()),
                Some("[2,10]".into()),
                Some("duplicate".into()),
            ];
            assert!(session
                .review_rows(input(vec![row.clone(), other]))
                .await
                .is_err());
        }
        let review = session.review_rows(input(vec![row])).await?;
        let inserted = session.apply_rows(review, &id()).await?;
        assert_eq!(inserted.applied, 1, "{inserted:?}");
        for delete in [false, true] {
            let data = session.browse("dbunk", table, None, 0, 5, &id()).await?;
            let index = data.columns.iter().position(|c| c.name == "note").unwrap();
            if delete {
                assert_eq!(data.rows[0][index].as_deref(), Some("changed"));
            }
            let action = if delete {
                RowsAction::Delete
            } else {
                RowsAction::Update {
                    values: vec![(index, Some("changed".into()))],
                }
            };
            let change = RowsChange {
                database: "dbunk".into(),
                table: table.into(),
                epoch: session.data_epoch().unwrap(),
                columns: data.columns.iter().map(|c| c.name.clone()).collect(),
                rows: data.rows,
                action,
            };
            let review = session.review_rows(change).await?;
            let outcome = session.apply_rows(review, &id()).await?;
            assert_eq!(outcome.applied, 1, "{outcome:?}");
        }
    }
    Ok(())
}

async fn exercise_rows(
    session: &RemoteSession,
    engine: &str,
    db: &str,
    table: &str,
) -> Result<(), String> {
    let change = |action, rows| RowsChange {
        database: db.into(),
        table: table.into(),
        epoch: session.data_epoch().unwrap(),
        columns: vec!["id".into(), "label".into()],
        rows,
        action,
    };
    let values = |label: &str| {
        (2..=3)
            .map(|n| vec![Some(n.to_string()), Some(label.into())])
            .collect::<Vec<_>>()
    };
    let update = || RowsAction::Update {
        values: vec![(1, Some("done".into()))],
    };
    let mut changed = values("雪");
    changed[1][1] = Some("it's three".into());
    let distinct = RowsAction::UpdateEach {
        rows: changed.iter().map(|r| vec![(1, r[1].clone())]).collect(),
    };
    for (action, rows) in [
        (RowsAction::Insert, values("new")),
        (distinct, values("new")),
        (update(), changed),
    ] {
        let reviewed = session.review_rows(change(action, rows)).await?;
        let outcome = session.apply_rows(reviewed, &id()).await?;
        assert_eq!(outcome.applied, 2, "{outcome:?}");
    }
    // A stale second row rolls SQL Server back. Cassandra keeps its
    // earlier conditional write, never replaying either statement.
    let atomic = engine != "Cassandra";
    let mut stale = values("done");
    stale[1][1] = Some("outdated".into());
    let reviewed = session
        .review_rows(change(RowsAction::Delete, stale))
        .await?;
    let outcome = session.apply_rows(reviewed, &id()).await?;
    assert_eq!(outcome.applied, usize::from(!atomic), "{outcome:?}");
    assert!(outcome.error.is_some() && !outcome.uncertain, "{outcome:?}");
    let remaining = session.browse(db, table, None, 0, 101, &id()).await?;
    assert_eq!(remaining.rows.len(), if atomic { 3 } else { 2 });
    if atomic {
        assert!(remaining.rows.iter().any(|r| r[0].as_deref() == Some("2")));
        let remove = session
            .review_rows(change(RowsAction::Delete, vec![values("done")[0].clone()]))
            .await?;
        assert_eq!(session.apply_rows(remove, &id()).await?.applied, 1);
    }
    assert!(remaining
        .rows
        .iter()
        .any(|row| row[0].as_deref() == Some("3") && row[1].as_deref() == Some("done")));
    let inserted = dataset::Dataset {
        columns: vec!["id".into(), "label".into()],
        types: vec!["int".into(), "text".into()],
        rows: vec![vec![Some("4".into()), Some("O'Brien".into())]],
        truncated: false,
    };
    let script = dataset::insert_script(&inserted, engine, db, table)?;
    let statements = [
        script,
        schema::statement(
            engine,
            db,
            table,
            schema::Change::AddColumn,
            "note",
            if engine == "Cassandra" {
                "text"
            } else {
                "nvarchar(40)"
            },
        )?,
        schema::statement(
            engine,
            db,
            table,
            schema::Change::CreateIndex,
            "by_note",
            "note",
        )?,
        schema::statement(engine, db, table, schema::Change::DropIndex, "by_note", "")?,
        schema::statement(engine, db, table, schema::Change::DropColumn, "note", "")?,
    ];
    for sql in statements {
        let QueryOutcome::NeedsConfirmation(_, review) = session.query(&sql, None, &id()).await?
        else {
            return Err("Missing review for generated statement".into());
        };
        session.query(&sql, Some(review), &id()).await?;
    }
    let result = session.browse(db, table, None, 0, 101, &id()).await?;
    assert!(result
        .rows
        .iter()
        .any(|r| r[1].as_deref() == Some("O'Brien")));
    assert_eq!(session.structure(db, table, &id()).await?.columns.len(), 2);
    Ok(())
}

// The runner starts two independent writable fixture servers. Move only the
// disposable Sentinel's advertised endpoint, leaving the old socket writable.
async fn redirect_fixture_sentinel(port: u16) -> Result<(), String> {
    let next = env::var("DBUNK_NEXT_PRIMARY")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let client = redis::Client::open(redis::ConnectionInfo {
        addr: redis::ConnectionAddr::Tcp("127.0.0.1".into(), port),
        redis: redis::RedisConnectionInfo {
            password: Some(env::var("DBUNK_SENTINEL_SECRET").unwrap()),
            ..Default::default()
        },
    })
    .map_err(|_| "Invalid Sentinel fixture")?;
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .map_err(|_| "Cannot contact fixture Sentinel")?;
    for args in [
        vec!["REMOVE".to_owned(), "dbunk".into()],
        vec![
            "MONITOR".into(),
            "dbunk".into(),
            "127.0.0.1".into(),
            next.to_string(),
            "1".into(),
        ],
        vec![
            "SET".into(),
            "dbunk".into(),
            "auth-pass".into(),
            env::var("DBUNK_FIXTURE_SECRET").unwrap(),
        ],
    ] {
        redis::cmd("SENTINEL")
            .arg(args)
            .query_async::<()>(&mut conn)
            .await
            .map_err(|_| "Cannot update the disposable Sentinel")?;
    }
    Ok(())
}

enum Grid<'a> {
    Sqlite(&'a sqlite_session::SqliteSession),
    Mysql(&'a mysql_sessions::MySqlSession),
    ClickHouse(&'a clickhouse::ClickHouseSession),
}

impl Grid<'_> {
    fn export(&self, namespace: &str, table: &str) -> Result<table_stream::Published, String> {
        stream_fixture(false, |sink| async move {
            match self {
                Self::Sqlite(s) => s
                    .export_table(s.ticket(), namespace.into(), table.into(), sink)
                    .await
                    .map_err(|e| e.to_string()),
                Self::Mysql(s) => s
                    .export_table(s.request_id(), namespace.into(), table.into(), sink)
                    .await
                    .map_err(|e| e.to_string()),
                Self::ClickHouse(s) => s.export_table(namespace, table, sink).await,
            }
        })
    }
    async fn browse(
        &self,
        namespace: &str,
        table: &str,
    ) -> Result<Vec<Vec<Option<String>>>, String> {
        match self {
            Self::Sqlite(s) => s
                .browse(s.ticket(), namespace.into(), table.into(), 0, 100)
                .await
                .map(|page| page.set.rows)
                .map_err(|e| e.to_string()),
            Self::Mysql(s) => s
                .browse(namespace.into(), table.into(), 0, 100, s.request_id())
                .await
                .map(|page| page.rows)
                .map_err(|e| e.to_string()),
            Self::ClickHouse(s) => s
                .browse(namespace, table, Some(("id", false)), 0, 100, &id())
                .await
                .map(|page| page.rows)
                .map_err(|e| e.message),
        }
    }
    async fn sorted(
        &self,
        namespace: &str,
        table: &str,
        column: &str,
        offset: u64,
        limit: u32,
    ) -> Result<Vec<Vec<Option<String>>>, String> {
        let order = Some((column.to_owned(), true));
        match self {
            Self::Sqlite(s) => s
                .browse_sorted(
                    s.ticket(),
                    namespace.into(),
                    table.into(),
                    offset,
                    limit,
                    order,
                )
                .await
                .map(|page| page.set.rows)
                .map_err(|e| e.to_string()),
            Self::Mysql(s) => s
                .browse_sorted(
                    namespace.into(),
                    table.into(),
                    offset,
                    limit,
                    order,
                    s.request_id(),
                )
                .await
                .map(|page| page.rows)
                .map_err(|e| e.to_string()),
            Self::ClickHouse(s) => s
                .browse(
                    namespace,
                    table,
                    Some((column, true)),
                    offset,
                    limit as usize,
                    &id(),
                )
                .await
                .map(|page| page.rows)
                .map_err(|e| e.message),
        }
    }

    async fn apply(&self, change: grid_changes::Change) -> Result<(), String> {
        let review = match self {
            Self::Sqlite(s) => s.review_rows(s.ticket(), change).await?,
            Self::Mysql(s) => s.review_rows(s.request_id(), change).await?,
            Self::ClickHouse(s) => s.review_rows(change).await?,
        };
        assert!(!review.sql().is_empty());
        let outcome = match self {
            Self::Sqlite(s) => s.apply_rows(s.ticket(), review).await?,
            Self::Mysql(s) => s.apply_rows(s.request_id(), review).await?,
            Self::ClickHouse(s) => s.apply_rows(review, &id()).await?,
        };
        if outcome.error.is_some() || outcome.applied != outcome.total || outcome.uncertain {
            return Err(format!("Unconfirmed grid changes: {outcome:?}"));
        }
        Ok(())
    }
}
async fn exercise_grid(grid: Grid<'_>, namespace: &str, table: &str) -> Result<(), String> {
    use grid_changes::{Action, Change};
    let change = |action, rows| Change {
        namespace: namespace.into(),
        table: table.into(),
        columns: vec!["id".into(), "label".into()],
        rows,
        action,
    };
    assert!(grid.browse(namespace, table).await?.is_empty());
    assert_eq!(grid.export(namespace, table)?.rows, 0);
    let input = delimited::parse("id,label\n1,one\n2,雪".as_bytes(), false)?;
    grid.apply(change(Action::Insert, input.rows.clone()))
        .await?;
    let original = grid.sorted(namespace, table, "id", 0, 100).await?;
    assert!(original.iter().eq(input.rows.iter().rev()));
    assert_eq!(grid.export(namespace, table)?.rows, 2);
    grid.apply(change(
        Action::Update {
            values: vec![(1, Some("O'Brien".into()))],
        },
        original,
    ))
    .await?;
    if !matches!(grid, Grid::ClickHouse(_)) {
        // Both labels are identical. The stable tie-breaker must return
        // different keys on consecutive single-row pages.
        for offset in 0..=1 {
            let page = grid.sorted(namespace, table, "label", offset, 1).await?;
            assert_eq!(page[0][0], input.rows[offset as usize][0]);
        }
    }
    let updated = grid.browse(namespace, table).await?;
    assert_eq!(updated.len(), 2);
    assert!(updated
        .iter()
        .all(|row| row[1].as_deref() == Some("O'Brien")));
    let distinct = Action::UpdateEach {
        rows: updated
            .iter()
            .map(|row| vec![(1, Some(format!("雪'{}", row[0].as_deref().unwrap())))])
            .collect(),
    };
    grid.apply(change(distinct, updated)).await?;
    let updated = grid.browse(namespace, table).await?;
    assert_eq!(updated.len(), 2);
    for row in &updated {
        assert_eq!(row[1], Some(format!("雪'{}", row[0].as_deref().unwrap())));
    }
    grid.apply(change(Action::Delete, updated)).await?;
    assert!(grid.browse(namespace, table).await?.is_empty());
    let batch = (1..=1001)
        .map(|i| vec![Some(i.to_string()), Some(format!("batch {i}"))])
        .collect();
    grid.apply(change(Action::Insert, batch)).await?;
    assert_eq!(grid.export(namespace, table)?.rows, 1001);
    Ok(())
}

async fn postgres_import(
    backend: &Backend,
    connection: &str,
    intent: csv_transfers::CsvInspectionIntent,
    label: &str,
) -> Result<(), csv_transfers::CsvError> {
    use csv_transfers::*;
    let inspection_id = CsvInspectionId::new();
    backend.begin_csv_inspection(inspection_id, connection.into(), intent)?;
    loop {
        let state = backend.get_csv_inspection(inspection_id)?;
        match state.phase {
            CsvInspectionPhase::Ready => break,
            CsvInspectionPhase::Preparing => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await
            }
            _ => return Err(state.failure.unwrap_or(CsvError::Cancelled)),
        }
    }
    let inspection = backend.csv_inspection(inspection_id)?;
    assert_eq!(inspection.data().file_name.as_deref(), Some(label));
    let mapping = ["id", "label"]
        .iter()
        .enumerate()
        .map(|(source_index, name)| CsvMapping {
            source_index,
            target_column: (*name).into(),
        })
        .collect();
    let review = backend.review_csv_import(inspection, mapping)?;
    let job = CsvTransferAttemptId::new();
    if let CsvTransferSubmission::NeedsConfirmation(token) =
        backend.begin_csv_transfer(job, review)?
    {
        assert!(matches!(
            backend.confirm_csv_transfer(*token)?,
            CsvTransferSubmission::Accepted(_)
        ));
    }
    loop {
        let state = backend.get_csv_transfer(job)?;
        if state.phase.terminal() && state.cleanup != CsvCleanup::Pending {
            assert_eq!(
                state.phase,
                CsvTransferPhase::Completed,
                "{:?}",
                state.failure
            );
            assert_eq!(state.rows_committed, Some(50001));
            assert_eq!(state.cleanup, CsvCleanup::Complete);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    backend.release_csv_transfer(job)?;
    Ok(())
}
