//! Logical export into a private, not-yet-published destination. The two
//! database names are fixed, since SQLCipher incorporates them into SQL.
use super::*;
const COPY:&str="Could not copy the SQLite database. Check the source settings, schema and available disk space";
const CHECK: &str = "SQLite could not verify the copied database. No file was published";

pub struct SqliteCopySource {
    pub path: String,
    pub key: String,
    pub cipher_options: String,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct SourceCipher {
    compatibility: Option<u8>,
    page_size: Option<u32>,
    raw_key: bool,
    plaintext_header_size: Option<u32>,
    salt: Option<String>,
    use_hmac: Option<bool>,
    kdf_iter: Option<u32>,
    kdf_hash: Option<crate::CipherHash>,
    hmac_hash: Option<crate::CipherHash>,
}

impl SqliteCopySource {
    fn settings(&self) -> Result<AdapterOptions, String> {
        let values: SourceCipher = if self.cipher_options.trim().is_empty() {
            SourceCipher::default()
        } else {
            if self.key.is_empty() {
                return Err("Source cipher settings need a source key".into());
            }
            serde_json::from_str(&self.cipher_options)
                .map_err(|_| "Check the source cipher JSON and option names")?
        };
        Ok(AdapterOptions {
            sqlcipher: !self.key.is_empty(),
            cipher_compatibility: values.compatibility,
            cipher_page_size: values.page_size,
            cipher_raw_key: values.raw_key,
            cipher_plaintext_header_size: values.plaintext_header_size,
            cipher_salt: values.salt,
            cipher_use_hmac: values.use_hmac,
            cipher_kdf_iter: values.kdf_iter,
            cipher_kdf_hash: values.kdf_hash,
            cipher_hmac_hash: values.hmac_hash,
            ..Default::default()
        })
    }
}

pub(super) async fn snapshot(
    config: SqliteConnectOptions,
    settings: &AdapterOptions,
    password: &str,
    source: SqliteCopySource,
) -> Result<(), String> {
    check_sqlite_file(&source.path).await?;
    validate(settings)?;
    let src = source.settings()?;
    // ATTACH reads existing schemas immediately, before per-file cipher
    // settings can run. Open the source as main with mode=ro instead.
    // Scope read-only to that URI so the empty destination remains writable.
    let mut url = reqwest::Url::from_file_path(&source.path).map_err(|_| COPY)?;
    url.query_pairs_mut().append_pair("mode", "ro");
    let mut db = open(
        SqliteConnectOptions::new()
            .filename(url.as_str())
            .create_if_missing(false)
            .disable_statement_logging()
            .pragma("trusted_schema", "OFF"),
        &src,
        &source.key,
        true,
    )
    .await?;
    let key = if settings.sqlcipher {
        key_text(settings.cipher_raw_key, password)?
    } else {
        String::new()
    };
    let mut target = reqwest::Url::from_file_path(config.get_filename()).map_err(|_| COPY)?;
    target.query_pairs_mut().append_pair("mode", "rw");
    sqlx::query("ATTACH DATABASE ? AS dbunk_copy KEY ?")
        .bind(target.as_str())
        .bind(key)
        .execute(&mut db)
        .await
        .map_err(|_| COPY)?;
    for setting in cipher_settings(settings, password)? {
        sqlx::query(&format!("PRAGMA dbunk_copy.{setting}"))
            .execute(&mut db)
            .await
            .map_err(|_| COPY)?;
    }
    // One consistent snapshot, including the database-level header values
    // and the sequence counters that can exceed the current largest row ID.
    let mut tx = db.begin().await.map_err(|_| COPY)?;
    let user: i64 = sqlx::query_scalar("PRAGMA main.user_version")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    let app: i64 = sqlx::query_scalar("PRAGMA main.application_id")
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    let has_sequence: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='sqlite_sequence')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| COPY)?;
    sqlx::query("SELECT sqlcipher_export('dbunk_copy','main')")
        .execute(&mut *tx)
        .await
        .map_err(|_| COPY)?;
    if has_sequence {
        sqlx::query("DELETE FROM dbunk_copy.sqlite_sequence")
            .execute(&mut *tx)
            .await
            .map_err(|_| COPY)?;
        sqlx::query("INSERT INTO dbunk_copy.sqlite_sequence SELECT * FROM main.sqlite_sequence")
            .execute(&mut *tx)
            .await
            .map_err(|_| COPY)?;
    }
    for (name, value) in [("user_version", user), ("application_id", app)] {
        sqlx::query(&format!("PRAGMA dbunk_copy.{name} = {value}"))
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
    async fn legacy_source_and_custom_destination_use_independent_cipher_settings() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("old ?#%.db");
        let legacy = AdapterOptions {
            sqlcipher: true,
            cipher_compatibility: Some(3),
            ..Default::default()
        };
        create(&original, &legacy, "legacy").await.unwrap();
        let mut db = open(
            SqliteConnectOptions::new().filename(&original),
            &legacy,
            "legacy",
            false,
        )
        .await
        .unwrap();
        sqlx::raw_sql("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('hello')")
            .execute(&mut db)
            .await
            .unwrap();
        db.close().await.unwrap();
        let before = std::fs::read(&original).unwrap();
        let dest = dir.path().join("new.db");
        let custom = AdapterOptions {
            sqlcipher: true,
            cipher_page_size: Some(8192),
            cipher_plaintext_header_size: Some(32),
            cipher_salt: Some("ff".repeat(16)),
            cipher_kdf_iter: Some(250000),
            cipher_kdf_hash: Some(crate::CipherHash::Sha256),
            ..Default::default()
        };
        let source = |options: &str| {
            Some(SqliteCopySource {
                path: original.to_string_lossy().into_owned(),
                key: "legacy".into(),
                cipher_options: options.into(),
            })
        };
        for bad in [r#"{"compatibility":4}"#, r#"{"compatiblity":3}"#] {
            assert!(create_from(&dest, &custom, "new", source(bad))
                .await
                .is_err());
            assert!(!dest.exists());
        }
        create_from(&dest, &custom, "new", source(r#"{"compatibility":3}"#))
            .await
            .unwrap();
        assert_eq!(before, std::fs::read(&original).unwrap());
        let mut check = open(
            SqliteConnectOptions::new().filename(&dest).read_only(true),
            &custom,
            "new",
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT v FROM t")
                .fetch_one(&mut check)
                .await
                .unwrap(),
            "hello"
        );
        check.close().await.unwrap();
    }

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
            let source = |key: &str| {
                Some(SqliteCopySource {
                    path: from.to_string_lossy().into_owned(),
                    key: key.to_owned(),
                    cipher_options: String::new(),
                })
            };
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
