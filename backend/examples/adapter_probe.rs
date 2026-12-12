//! Run only from tools/native/adapter_fixtures.py against a new loopback fixture.
use dbunk_lib::backend::{
    clickhouse::ClickHouseQueryOutcome,
    remote::{CellChange, QueryOutcome},
    server_tools::server_tools,
    *,
};
use serde_json::json;
use std::env;
use uuid::Uuid;

fn id() -> String {
    Uuid::new_v4().to_string()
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
    let root = tempfile::tempdir().map_err(|_| "Cannot create profile")?;
    let backend =
        Backend::create_native_profile(&root.path().canonicalize().unwrap().join("profile"))
            .await?;
    backend
        .configure_development_credentials(DevelopmentStorageMode::PlainSqlite, None)
        .await?;
    let mut form = json!({"name":kind,"host":"127.0.0.1","port":port,"user":"dbunk","environment":"test","safeMode":"strict","readOnly":false});
    let mut extra = match kind.as_str() {
        "postgres" | "postgres-tls" | "postgres-alternate" => {
            json!({"engine":"PostgreSQL","database":"postgres","tls":{"mode":"disable"},"driverOptions":{"applicationName":"dbunk_probe","lockTimeoutMs":1200}})
        }
        "mysql" | "mysql-tls" | "mysql-verified" | "mariadb" | "mysql-failover" => {
            json!({"engine":"MySQL","database":"dbunk","ssl":kind=="mysql-tls","options":{"mysqlTls":if kind=="mysql-tls" {"required"} else {"disabled"}}})
        }
        "redis" | "redis-tls" | "redis-cluster" | "sentinel" => {
            json!({"engine":"Redis","user":"","dbNumber":0,"useTls":kind=="redis-tls","verifyTlsCert":true,"options":{"redisResp3":true,"redisCluster":kind=="redis-cluster"}})
        }
        "clickhouse" | "clickhouse-tcp" | "clickhouse-tls" | "clickhouse-tcp-tls" => {
            json!({"engine":"ClickHouse","database":"default","useHttps":kind.ends_with("-tls"),"urlPath":"","options":{"clickhouseNative":kind.contains("-tcp"),"clickhouseSession":!kind.contains("-tcp"),"clickhouseSettings":"max_block_size=8192"}})
        }
        "sqlserver" | "sqlserver-tls" | "sqlserver-verified" => {
            json!({"engine":"SQL Server","database":"tempdb","user":"sa","useTls":kind=="sqlserver-tls","verifyTlsCert":false})
        }
        "cassandra" | "cassandra-tls" => {
            json!({"engine":"Cassandra","database":"","user":"","useTls":kind.ends_with("-tls"),"verifyTlsCert":true,"options":{"cassandraPageSize":128,"cassandraKeepaliveSecs":20,"compression":"lz4","consistency":"LOCAL_ONE"}})
        }
        _ => return Err("Unknown fixture".into()),
    };
    if kind == "postgres-alternate" {
        form["port"] = json!(env::var("DBUNK_REFUSED_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap());
        extra["driverOptions"]["alternateHosts"] = json!(format!("127.0.0.1:{port}"));
    }
    if kind == "postgres-tls" {
        extra["driverOptions"]["channelBinding"] = json!("require");
        extra["tls"] = json!({"mode":"verify-full","serverName":"localhost","rootCertPath":env::var("DBUNK_CA").unwrap()});
    }
    if kind.starts_with("sqlserver") {
        extra["options"] = json!({"sqlApplicationName":"dbunk-test","sqlLanguage":"us_english","sqlDateFormat":"ymd","sqlLockTimeoutMs":1500,"transactionIsolation":"READ COMMITTED"});
    }
    if kind.starts_with("mysql") || kind == "mariadb" {
        extra["options"]["mysqlSqlMode"] = json!("STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION");
        extra["options"]["mysqlLockWaitSecs"] = json!(13);
        extra["options"]["transactionIsolation"] = json!("READ COMMITTED");
    }
    if kind == "sqlserver-verified" {
        extra["useTls"] = json!(true);
        extra["verifyTlsCert"] = json!(true);
    }
    if kind == "mysql-verified" {
        extra["ssl"] = json!(true);
        extra["options"]["mysqlTls"] = json!("verify-identity");
    }
    if kind == "redis-tls" {
        extra["options"]["clientCert"] = json!(env::var("DBUNK_CLIENT_CERT").unwrap());
        extra["options"]["clientKey"] = json!(env::var("DBUNK_CLIENT_KEY").unwrap());
    }
    if let Ok(ca) = env::var("DBUNK_CA") {
        if kind != "postgres-tls" {
            extra["options"]["caPath"] = json!(ca);
            extra["options"]["serverName"] = json!("localhost");
        }
    }
    if kind == "sentinel" {
        extra["options"]["redisSentinel"] = json!("dbunk");
    }
    if kind == "mysql-failover" {
        form["port"] = json!(env::var("DBUNK_REFUSED_PORT")
            .unwrap()
            .parse::<u16>()
            .unwrap());
        extra["options"]["mysqlHosts"] = json!(format!("127.0.0.1:{port}"));
    }
    form.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    if env::var("DBUNK_CA").is_ok() {
        let mut wrong = form.clone();
        let key = if kind == "postgres-tls" {
            "tls"
        } else {
            "options"
        };
        wrong[key]["serverName"] = json!("wrong-name.invalid");
        let wrong = serde_json::from_value(wrong).map_err(|e| e.to_string())?;
        let rejected = backend
            .test_development_engine_connection(None, wrong, secret.clone())
            .await;
        if !matches!(rejected, Ok(DevelopmentConnectionTest::Failed { .. })) {
            return Err("Wrong TLS identity did not produce a failed connection".into());
        }
    }
    let form: DevelopmentEngineConnection =
        serde_json::from_value(form).map_err(|e| e.to_string())?;
    let sentinel = if kind == "sentinel" {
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
            if kind == "mysql-failover" {
                assert!(matches!(
                    backend
                        .health_check_development_connection(id_conn.clone())
                        .await?,
                    DevelopmentConnectionTest::Reachable { .. }
                ));
            }
            let session = backend
                .open_mysql_session(id_conn)
                .await
                .map_err(|e| format!("{e:?}"))?;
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
            session.close().await;
        }
        DevelopmentEngineConnection::Redis(_) => {
            let session = backend.open_redis_session(id_conn).await?;
            let _info = session.overview().await.map_err(|e| format!("{e:?}"))?;
            for key in ["alpha", "beta"] {
                let result = session
                    .run(
                        vec![
                            b"SET".to_vec(),
                            key.as_bytes().to_vec(),
                            b"example".to_vec(),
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
        }
        DevelopmentEngineConnection::ClickHouse(_) => {
            let session = backend
                .open_clickhouse_session(id_conn)
                .await
                .map_err(|e| e.message)?;
            let _catalog = session.catalog().await.map_err(|e| e.message)?;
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
            for (tool, sql) in server_tools("ClickHouse") {
                session
                    .query(sql, true, &id())
                    .await
                    .map_err(|e| format!("{tool}: {}", e.message))?;
            }
            session.close().await;
        }
        DevelopmentEngineConnection::SqlServer(_) | DevelopmentEngineConnection::Cassandra(_) => {
            let session = backend.open_remote_session(id_conn).await?;
            let table = if kind == "sqlserver-tls" {
                "items_tls"
            } else {
                "items"
            };
            let (db, setup) = if kind.starts_with("cassandra") {
                ("dbunk",vec![
              "CREATE KEYSPACE dbunk WITH replication = {'class':'SimpleStrategy','replication_factor':1}",
              "CREATE TABLE dbunk.items (id int PRIMARY KEY, label text)",
              "INSERT INTO dbunk.items (id,label) VALUES (1,'before')"])
            } else {
                ("dbo",vec!["CREATE TABLE dbo.items(id int PRIMARY KEY, label nvarchar(60))\nGO\nINSERT INTO dbo.items VALUES(1,N'before')"])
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
            session.close().await;
        }
        DevelopmentEngineConnection::PostgreSQL(_) => {
            assert!(matches!(
                backend.health_check_development_connection(id_conn).await?,
                DevelopmentConnectionTest::Reachable { .. }
            ));
        }
        DevelopmentEngineConnection::SQLite(_) => unreachable!(),
    }
    backend.shutdown().await?;
    println!("{kind} passed");
    Ok(())
}
