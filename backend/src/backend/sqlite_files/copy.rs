//! Logical export into a private, not-yet-published destination. The two
//! database names are fixed, since SQLCipher incorporates them into SQL.
use super::*;
const COPY:&str="Could not copy the SQLite database. Check the source settings, schema and available disk space";
const CHECK: &str = "SQLite could not verify the copied database. No file was published";

pub(super) async fn snapshot(
    config: SqliteConnectOptions,
    settings: &AdapterOptions,
    password: &str,
    source: &str,
    key: &str,
) -> Result<(), String> {
    check_sqlite_file(source).await?;
    if !key.is_empty() {
        key_text(false, key)?;
    }
    let mut destination = settings.clone();
    destination.sqlite_attachments.clear();
    let mut db = open(
        config.clone().disable_statement_logging(),
        &destination,
        password,
        false,
    )
    .await?;
    sqlx::query("PRAGMA trusted_schema = OFF")
        .execute(&mut db)
        .await
        .map_err(|_| COPY)?;
    let mut url = reqwest::Url::from_file_path(source).map_err(|_| COPY)?;
    url.query_pairs_mut().append_pair("mode", "ro");
    sqlx::query("ATTACH DATABASE ? AS dbunk_source KEY ?")
        .bind(url.as_str())
        .bind(key)
        .execute(&mut db)
        .await
        .map_err(|_| "Could not open the source read-only. Check its file and key")?;
    // One consistent snapshot, including the database-level header values
    // and the sequence counters that can exceed the current largest row ID.
    let mut tx = db.begin().await.map_err(|_| COPY)?;
    let user: i64 = sqlx::query_scalar("PRAGMA dbunk_source.user_version")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    let app: i64 = sqlx::query_scalar("PRAGMA dbunk_source.application_id")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    let has_sequence: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM dbunk_source.sqlite_schema WHERE name='sqlite_sequence')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| COPY)?;
    sqlx::query("SELECT sqlcipher_export('main','dbunk_source')")
        .execute(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    if has_sequence {
        sqlx::query("DELETE FROM main.sqlite_sequence")
            .execute(&mut *tx)
            .await
            .map_err(|_| COPY)?;
        sqlx::query("INSERT INTO main.sqlite_sequence SELECT * FROM dbunk_source.sqlite_sequence")
            .execute(&mut *tx)
            .await
            .map_err(|_| COPY)?;
    }
    for (name, value) in [("user_version", user), ("application_id", app)] {
        sqlx::query(&format!("PRAGMA main.{name} = {value}"))
            .execute(&mut *tx)
            .await
            .map_err(|_| COPY)?;
    }
    tx.commit().await.map_err(|_| COPY)?;
    db.close().await.map_err(|_| COPY)?;
    let mut verify = open(config.read_only(true), settings, password, true).await?;
    let ok = sqlx::query_scalar::<_, String>("PRAGMA main.integrity_check(1)")
        .fetch_one(&mut verify)
        .await
        .map_err(|_| CHECK)?;
    if ok != "ok" {
        return Err(CHECK.into());
    }
    verify.close().await.map_err(|_| CHECK.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn copies_plain_and_encrypted_data_without_modifying_the_source_or_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.db");
        let plain = AdapterOptions::default();
        let encrypted = AdapterOptions {
            sqlcipher: true,
            ..Default::default()
        };
        create(&original, &plain, "").await.unwrap();
        let mut db = open(
            SqliteConnectOptions::new().filename(&original),
            &plain,
            "",
            false,
        )
        .await
        .unwrap();
        sqlx::raw_sql("PRAGMA user_version=17; PRAGMA application_id=42; CREATE TABLE data(id INTEGER PRIMARY KEY AUTOINCREMENT,v BLOB); INSERT INTO data VALUES(1,x'00FE'),(3,NULL); DELETE FROM data WHERE id=3; CREATE INDEX ix_data ON data(v); CREATE VIEW v AS SELECT * FROM data;").execute(&mut db).await.unwrap();
        db.close().await.unwrap();
        let mut from = original;
        let mut old = "";
        for (file, opts, new) in [
            ("one", &encrypted, "first"),
            ("two", &encrypted, "second"),
            ("three", &plain, ""),
        ] {
            let before = std::fs::read(&from).unwrap();
            let next = dir.path().join(file);
            let source = |key: &str| Some((from.to_string_lossy().into_owned(), key.to_owned()));
            if !old.is_empty() {
                assert!(create_from(&next, opts, new, source("wrong"))
                    .await
                    .is_err());
                assert!(!next.exists());
            }
            create_from(&next, opts, new, source(old)).await.unwrap();
            assert!(create_from(&next, opts, new, source(old)).await.is_err());
            assert_eq!(std::fs::read(&from).unwrap(), before);
            let mut read = open(SqliteConnectOptions::new().filename(&next), opts, new, true)
                .await
                .unwrap();
            let actual:(String,i64,i64,i64)=sqlx::query_as("SELECT hex(v), (SELECT seq FROM sqlite_sequence WHERE name='data'),(SELECT * FROM pragma_user_version),(SELECT * FROM pragma_application_id) FROM v").fetch_one(&mut read).await.unwrap();
            assert_eq!(actual, ("00FE".into(), 3, 17, 42));
            read.close().await.unwrap();
            assert_eq!(
                std::fs::read(&next)
                    .unwrap()
                    .starts_with(b"SQLite format 3\0"),
                new.is_empty()
            );
            from = next;
            old = new;
        }
    }
}
