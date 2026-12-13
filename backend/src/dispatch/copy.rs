//! Compatibility transfers never pass through display strings. Keep one
//! source stream and one destination transaction wherever the engine permits.
use super::{introspect, relational, row_writes};
use crate::{
    clickhouse,
    postgres::{
        mutations,
        query::{database_error, session, write_session},
        row_budget,
    },
    qualified_table_name, quote_backtick, quote_double, CopyTableResult, DatabaseEngine as Engine,
    StoredConnection,
};
use futures_util::TryStreamExt;
use sqlx::{
    any::{AnyRow, AnyTypeInfoKind},
    Row, ValueRef,
};
use std::time::Instant;
use tokio_postgres::SimpleQueryMessage;

type Record = Vec<Option<String>>;

fn decode(row: AnyRow) -> Result<Record, String> {
    use AnyTypeInfoKind::*;
    (0..row.len())
        .map(|i| {
            let raw = row.try_get_raw(i).map_err(|e| e.to_string())?;
            let value = match raw.type_info().kind() {
                Null => return Ok(None),
                Bool => row.try_get::<bool, _>(i).map(|v| v.to_string()),
                SmallInt => row.try_get::<i16, _>(i).map(|v| v.to_string()),
                Integer => row.try_get::<i32, _>(i).map(|v| v.to_string()),
                BigInt => row.try_get::<i64, _>(i).map(|v| v.to_string()),
                Real => row.try_get::<f32, _>(i).map(|v| v.to_string()),
                Double => row.try_get::<f64, _>(i).map(|v| v.to_string()),
                Text => row.try_get::<String, _>(i),
                Blob => return Err("Use the native transfer tool for binary source columns".into()),
            }
            .map_err(|e| e.to_string())?;
            Ok(Some(value))
        })
        .collect()
}

enum Writer<'a> {
    Postgres {
        tx: tokio_postgres::Transaction<'a>,
        override_identity: bool,
    },
    Sqlx(sqlx::AnyConnection),
    ClickHouse,
}

struct Target<'a> {
    writer: Writer<'a>,
    profile: &'a StoredConnection,
    schema: &'a str,
    table: &'a str,
    columns: Vec<String>,
    rows: Vec<Record>,
    bytes: usize,
    sent: u64,
    batch: usize,
}

impl Target<'_> {
    async fn add(&mut self, row: Record) -> Result<(), String> {
        if row.len() != self.columns.len() {
            return Err("The source row width changed during the copy".into());
        }
        let size = row_budget::retained_row_bytes(&row, None);
        if size > row_budget::MAX_ROW_BYTES {
            return Err("A source row exceeds the copy limit".into());
        }
        if self.rows.len() >= self.batch || self.bytes + size > row_budget::MAX_RESPONSE_BYTES {
            self.flush().await?;
        }
        self.bytes += size;
        self.rows.push(row);
        Ok(())
    }

    async fn flush(&mut self) -> Result<(), String> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let written = match &mut self.writer {
            Writer::Postgres {
                tx,
                override_identity,
            } => {
                mutations::insert_batch(
                    tx,
                    self.schema,
                    self.table,
                    &self.columns,
                    &self.rows,
                    *override_identity,
                )
                .await?
            }
            Writer::Sqlx(conn) => {
                row_writes::insert_batch(
                    conn,
                    &self.profile.engine(),
                    self.schema,
                    self.table,
                    &self.columns,
                    &self.rows,
                )
                .await?
            }
            Writer::ClickHouse => {
                relational::import_rows(
                    self.profile,
                    self.schema,
                    self.table,
                    &self.columns,
                    &self.rows,
                    false,
                )
                .await?
                .rows_affected
            }
        };
        self.sent += written;
        if written != self.rows.len() as u64 {
            return Err("The destination did not accept every source row".into());
        }
        self.rows.clear();
        self.bytes = 0;
        Ok(())
    }

    async fn transfer(
        &mut self,
        source: &StoredConnection,
        schema: &str,
        table: &str,
    ) -> Result<(), String> {
        let engine = source.engine();
        let from = qualified_table_name(&engine, schema, table);
        let projection = self
            .columns
            .iter()
            .map(|name| match engine {
                Engine::MySQL | Engine::ClickHouse => quote_backtick(name),
                _ => quote_double(name),
            })
            .collect::<Vec<_>>();
        // Always qualify SQLite names. Otherwise an unknown quoted name
        // can become a string constant repeated on every row.
        let sql = format!(
            "SELECT src.{} FROM {from} AS src",
            projection.join(", src.")
        );
        match engine {
            Engine::PostgreSQL => {
                let conn = session(source).await?;
                let stream = conn
                    .client
                    .simple_query_raw(&sql)
                    .await
                    .map_err(database_error)?;
                tokio::pin!(stream);
                while let Some(part) = stream.try_next().await.map_err(database_error)? {
                    if let SimpleQueryMessage::Row(row) = part {
                        let values = (0..row.len())
                            .map(|i| row.try_get(i).map(|v| v.map(str::to_owned)))
                            .collect::<Result<_, _>>()
                            .map_err(database_error)?;
                        self.add(values).await?;
                    }
                }
                conn.close().await;
            }
            Engine::MySQL | Engine::SQLite => {
                let mut conn = relational::sqlx_connect(source).await?;
                let mut stream = sqlx::query(&sql).fetch(&mut conn);
                while let Some(row) = stream.try_next().await.map_err(|e| e.to_string())? {
                    self.add(decode(row)?).await?;
                }
            }
            Engine::ClickHouse => {
                let driver =
                    clickhouse::driver::Driver::new(source.clone()).map_err(|e| e.message)?;
                let (tx, mut rx) = tokio::sync::mpsc::channel(2);
                let consume = async {
                    while let Some(row) = rx.recv().await {
                        self.add(row).await?;
                    }
                    Ok::<_, String>(())
                };
                tokio::try_join!(driver.copy_rows(&sql, tx), consume)?;
            }
            Engine::Redis | Engine::SqlServer | Engine::Cassandra => {
                unreachable!("non-relational copy")
            }
        }
        self.flush().await
    }
}

pub(super) async fn copy_table_rows(
    source: &StoredConnection,
    destination: &StoredConnection,
    source_schema: &str,
    source_table: &str,
    destination_schema: &str,
    destination_table: &str,
    page_size: u32,
) -> Result<CopyTableResult, String> {
    let start = Instant::now();
    if destination.policy().read_only {
        return Err("The destination is read-only".into());
    }
    let engine = destination.engine();
    let structure = match engine {
        Engine::MySQL | Engine::SQLite => {
            introspect::fetch_table_structure(destination, destination_schema, destination_table)
                .await?
        }
        _ => {
            relational::fetch_table_structure(destination, destination_schema, destination_table)
                .await?
        }
    };
    let override_identity = structure
        .columns
        .iter()
        .any(|c| c.derivation_kind.as_deref() == Some("IDENTITY ALWAYS"));
    let columns = structure
        .columns
        .into_iter()
        .filter(|column| {
            matches!(
                column.derivation_kind.as_deref(),
                None | Some("IDENTITY BY DEFAULT" | "IDENTITY ALWAYS")
            )
        })
        .map(|column| column.name)
        .collect::<Vec<_>>();
    if columns.is_empty() {
        return Err("No writable destination columns".into());
    }
    let mut batch = page_size.clamp(1, 1000) as usize;
    let mut pg;
    let writer = match engine {
        Engine::PostgreSQL => {
            batch = batch.min(mutations::batch_limit(columns.len())?);
            pg = write_session(destination).await?;
            Writer::Postgres {
                override_identity,
                tx: pg
                    .client_mut()?
                    .transaction()
                    .await
                    .map_err(database_error)?,
            }
        }
        Engine::SQLite | Engine::MySQL => Writer::Sqlx(
            row_writes::begin_write(destination, destination_schema, destination_table).await?,
        ),
        Engine::ClickHouse => Writer::ClickHouse,
        Engine::Redis | Engine::SqlServer | Engine::Cassandra => {
            unreachable!("non-relational copy")
        }
    };
    let mut target = Target {
        writer,
        profile: destination,
        schema: destination_schema,
        table: destination_table,
        columns,
        rows: vec![],
        batch,
        sent: 0,
        bytes: 0,
    };
    if let Err(e) = target.transfer(source, source_schema, source_table).await {
        return Err(match target.writer {
            Writer::ClickHouse => format!("{} rows confirmed in prior batches. {e}", target.sent),
            Writer::Sqlx(mut conn) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut conn).await;
                e
            }
            Writer::Postgres { tx, .. } => {
                let _ = tx.rollback().await;
                e
            }
        });
    }
    match target.writer {
        Writer::Postgres { tx, .. } => mutations::commit(tx).await?,
        Writer::Sqlx(conn) => row_writes::commit(conn).await?,
        Writer::ClickHouse => (),
    }
    Ok(CopyTableResult {
        rows_copied: target.sent,
        runtime_ms: start.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::relational::sqlx_connect;
    use crate::{dispatch, CellEdit, CellEditKeyValue, StoredConnection};
    use sqlx::{Executor, Row};
    use std::env;

    async fn exercise(db: &StoredConnection, schema: &str) {
        let mut conn = sqlx_connect(db).await.unwrap();
        for sql in [
            "CREATE TABLE src (id int primary key, note varchar(50))",
            "CREATE TABLE dst (id int primary key, note varchar(50))",
            "INSERT INTO dst VALUES(3, 'original')",
        ] {
            conn.execute(sql).await.unwrap();
        }
        let rows: Vec<_> = [
            Some("NULL"),
            None,
            Some(""),
            Some("line\nbreak"),
            Some("NULL"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, note)| vec![Some((i + 1).to_string()), note.map(str::to_owned)])
        .collect();
        dispatch::import_rows(
            db,
            schema,
            "src",
            &["id".into(), "note".into()],
            &rows,
            false,
        )
        .await
        .unwrap();
        let transfer = || dispatch::copy_table_rows(db, db, schema, "src", schema, "dst", 1);
        assert!(transfer().await.is_err());
        let row = conn.fetch_one("SELECT note FROM dst").await.unwrap();
        assert_eq!(row.try_get::<String, _>(0).unwrap(), "original");
        conn.execute("DELETE FROM dst").await.unwrap();
        assert_eq!(transfer().await.unwrap().rows_copied, 5);
        let read = conn
            .fetch_all("SELECT note FROM dst ORDER BY id")
            .await
            .unwrap();
        for (expected, actual) in rows.iter().zip(read) {
            assert_eq!(actual.try_get::<Option<String>, _>(0).unwrap(), expected[1]);
        }
        let edit = |id: &str, v: &str| CellEdit {
            row_index: 0,
            identity: vec![CellEditKeyValue {
                column: "id".into(),
                value: Some(id.into()),
            }],
            set: vec![CellEditKeyValue {
                column: "note".into(),
                value: Some(v.into()),
            }],
        };
        dispatch::commit_cell_edits(db, schema, "dst", &[edit("1", "NULL")])
            .await
            .unwrap();
        assert!(dispatch::commit_cell_edits(
            db,
            schema,
            "dst",
            &[edit("1", "changed"), edit("9", "missing")]
        )
        .await
        .is_err());
        let ambiguous = vec![CellEditKeyValue {
            column: "note".into(),
            value: Some("NULL".into()),
        }];
        assert!(dispatch::delete_rows(db, schema, "dst", &[ambiguous])
            .await
            .is_err());
        let row = conn
            .fetch_one("SELECT note FROM dst WHERE id=1")
            .await
            .unwrap();
        assert_eq!(row.try_get::<String, _>(0).unwrap(), "NULL");
    }

    #[tokio::test]
    async fn sqlite_preserves_nulls_and_rolls_back_previous_copy_pages() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let profile = serde_json::from_value(serde_json::json!({
            "id":"sqlite","name":"sqlite","role":"read/write","database":file.path()
        }))
        .unwrap();
        exercise(&StoredConnection::SQLite(profile), "main").await;
    }

    #[tokio::test]
    #[ignore = "Requires tools/native/adapter_fixtures.py --relational-helpers"]
    async fn disposable_clickhouse_copy() {
        assert_eq!(
            env::var("DBUNK_ADAPTER_FIXTURE").as_deref(),
            Ok("disposable-loopback")
        );
        super::super::ensure_sqlx_drivers();
        let mut profile:crate::ClickHouseStoredConnection=serde_json::from_value(serde_json::json!({
            "id":"ch","name":"ClickHouse","role":"read/write","database":"default","host":"127.0.0.1",
            "port":env::var("DBUNK_HELPER_PORT").unwrap().parse::<u16>().unwrap(),
            "user":"dbunk","password":env::var("DBUNK_FIXTURE_SECRET").unwrap()
        })).unwrap();
        if let Ok(ca) = env::var("DBUNK_CA") {
            profile.use_https = true;
            profile.options.ca_path = Some(ca);
            profile.options.server_name = Some("localhost".into());
        }
        let http = StoredConnection::ClickHouse(profile.clone());
        crate::clickhouse::run_query(&http,"CREATE TABLE default.copy_stream ENGINE=MergeTree ORDER BY tuple() AS SELECT number AS id, multiIf(number%3=0, NULL, number%3=1, 'NULL', '雪') AS note FROM numbers(10002)").await.unwrap();
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(env::var("DBUNK_FIXTURE_SECRET").unwrap());
        crate::clickhouse::run_query(
            &http,
            &format!(
                "CREATE USER reader IDENTIFIED WITH sha256_hash BY '{hash:x}' SETTINGS readonly=1"
            ),
        )
        .await
        .unwrap();
        crate::clickhouse::run_query(&http, "GRANT SELECT ON default.copy_stream TO reader")
            .await
            .unwrap();
        profile.user = "reader".to_owned();
        let http = StoredConnection::ClickHouse(profile.clone());
        profile.options.clickhouse_native = true;
        profile.port = env::var("DBUNK_TCP_PORT").unwrap().parse().unwrap();
        for source in [http, StoredConnection::ClickHouse(profile)] {
            let file = tempfile::NamedTempFile::new().unwrap();
            let destination = StoredConnection::SQLite(
                serde_json::from_value(serde_json::json!({
                    "id":"sqlite","name":"sqlite","role":"read/write","database":file.path()
                }))
                .unwrap(),
            );
            let mut conn = sqlx_connect(&destination).await.unwrap();
            conn.execute("CREATE TABLE dst(id integer PRIMARY KEY,note text)")
                .await
                .unwrap();
            let result = dispatch::copy_table_rows(
                &source,
                &destination,
                "default",
                "copy_stream",
                "main",
                "dst",
                127,
            )
            .await
            .unwrap();
            assert_eq!(result.rows_copied, 10002);
            let row = conn
                .fetch_one("SELECT sum(note IS NULL),sum(note='NULL'),sum(note='雪') FROM dst")
                .await
                .unwrap();
            for i in 0..3 {
                assert_eq!(row.try_get::<i64, _>(i).unwrap(), 3334);
            }
        }
    }

    #[tokio::test]
    #[ignore = "Requires tools/native/adapter_fixtures.py --relational-helpers"]
    async fn disposable_mysql_helpers() {
        assert_eq!(
            env::var("DBUNK_ADAPTER_FIXTURE").as_deref(),
            Ok("disposable-loopback")
        );
        let mut profile: crate::MySqlStoredConnection = serde_json::from_value(serde_json::json!({
            "id":"mysql","name":"MySQL","role":"read/write","database":"dbunk","host":"127.0.0.1",
            "port":env::var("DBUNK_HELPER_PORT").unwrap().parse::<u16>().unwrap(),
            "user":"dbunk","password":env::var("DBUNK_FIXTURE_SECRET").unwrap(),"ssl":false
        }))
        .unwrap();
        profile.options.mysql_sql_mode = Some("STRICT_TRANS_TABLES".into());
        profile.options.mysql_lock_wait_secs = Some(13);
        profile.options.mysql_statement_timeout_ms = Some(2500);
        profile.options.transaction_isolation = Some("read-committed".into());
        if let Ok(ca) = env::var("DBUNK_CA") {
            profile.ssl = true;
            profile.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyCa);
            profile.options.ca_path = Some(ca);
            profile.options.client_cert = env::var("DBUNK_CLIENT_CERT").ok();
            profile.options.client_key = env::var("DBUNK_CLIENT_KEY").ok();
            // The fixture certificate names localhost, not the loopback IP.
            let mut strict = profile.clone();
            strict.options.mysql_tls = Some(crate::MySqlTlsMode::VerifyIdentity);
            assert!(sqlx_connect(&StoredConnection::MySQL(strict))
                .await
                .is_err());
            let mut untrusted = profile.clone();
            untrusted.options.ca_path = Some(env::var("DBUNK_OTHER_CA").unwrap());
            assert!(sqlx_connect(&StoredConnection::MySQL(untrusted))
                .await
                .is_err());
        }
        let db = StoredConnection::MySQL(profile.clone());
        exercise(&db, "dbunk").await;
        let mut conn = sqlx_connect(&db).await.unwrap();
        assert!(conn
            .fetch_optional("SELECT 1 WHERE @@innodb_lock_wait_timeout = 13")
            .await
            .unwrap()
            .is_some());
        conn.execute("CREATE TABLE unsafe_table (id int) ENGINE=MyISAM")
            .await
            .unwrap();
        let kv = CellEditKeyValue {
            column: "id".into(),
            value: Some("7".into()),
        };
        assert!(
            dispatch::insert_row(&db, "dbunk", "unsafe_table", std::slice::from_ref(&kv))
                .await
                .is_err()
        );
        profile.options.mysql_sql_mode = Some("ANSI_QUOTES".into());
        assert!(
            dispatch::insert_row(&StoredConnection::MySQL(profile), "dbunk", "dst", &[kv])
                .await
                .is_err()
        );
    }
}
