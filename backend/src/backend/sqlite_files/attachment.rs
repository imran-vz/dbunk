//! ATTACH reads the schema before per-schema SQLCipher pragmas can run.
//! Never change process-wide cipher defaults to unlock a single file.
use super::*;
use crate::SqliteAttachment;
use ring::pbkdf2;
use std::io::Read;
use std::num::NonZeroU32;
use zeroize::Zeroizing;

pub(super) fn validate_options(file: &SqliteAttachment) -> Result<(), String> {
    if let Some(n) = file.kdf_iter {
        if file.snapshot.is_some()
            || file.key != AttachmentKey::Passphrase
            || !(1..=10_000_000).contains(&n)
        {
            return Err("Attachment kdfIter requires a separate passphrase and 1 to 10000000 iterations. Put snapshot settings inside snapshot".into());
        }
    }
    if let Some(cipher) = &file.snapshot {
        if !file.needs_key() || cipher.raw_key != (file.key == AttachmentKey::Raw) {
            return Err(
                "A SQLCipher snapshot needs its own key. Match rawKey to the attachment key type"
                    .into(),
            );
        }
        validate(&cipher.settings(true))?;
    }
    Ok(())
}

// SQLCipher 4 stores the PBKDF2 salt in the first 16 bytes. Supplying a
// raw key bypasses passphrase derivation but retains page authentication.
async fn derived_key(file: &SqliteAttachment, count: u32) -> Result<String, String> {
    let path = file.path.clone();
    let secret = Zeroizing::new(key_text(false, &file.secret)?);
    tokio::task::spawn_blocking(move || {
        use std::fmt::Write;
        let mut salt = [0; 16];
        std::fs::File::open(path)
            .and_then(|mut f| f.read_exact(&mut salt))
            .map_err(|_| "Could not read the encrypted attachment salt")?;
        let mut bytes = Zeroizing::new([0; 32]);
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA512,
            NonZeroU32::new(count).ok_or("Invalid iteration count")?,
            &salt,
            secret.as_bytes(),
            bytes.as_mut(),
        );
        let mut key = String::with_capacity(67);
        key.push_str("x'");
        for byte in bytes.iter() {
            write!(key, "{byte:02x}").expect("writing to string");
        }
        key.push('\'');
        Ok(key)
    })
    .await
    .map_err(|_| "Could not derive the attachment key")?
}

pub(super) async fn attach(
    conn: &mut SqliteConnection,
    file: &SqliteAttachment,
    settings: &AdapterOptions,
    secret: &str,
    read_only: bool,
) -> Result<(), String> {
    check_sqlite_file(&file.path).await?;
    let mut snapshot = None;
    let key = if let Some(cipher) = &file.snapshot {
        // A logical snapshot is explicitly requested. It never writes to
        // the source or exposes a temporary plaintext database on disk.
        let temp = tempfile::Builder::new()
            .prefix("dbunk-snapshot-")
            .tempfile()
            .map_err(|_| "Could not create a private SQLite snapshot")?;
        let config = SqliteConnectOptions::new()
            .filename(temp.path())
            .create_if_missing(false);
        let mut bytes = Zeroizing::new([0; 32]);
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, bytes.as_mut());
        let key = Zeroizing::new(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let target = AdapterOptions {
            sqlcipher: true,
            cipher_raw_key: true,
            ..Default::default()
        };
        let source = SqliteCopySource {
            path: file.path.clone(),
            key: file.secret.clone(),
            cipher_options: serde_json::to_string(cipher)
                .map_err(|_| "Invalid snapshot settings")?,
        };
        Box::pin(copy::snapshot(config, &target, &key, source)).await?;
        snapshot = Some(temp);
        key_text(true, &key)?
    } else if let Some(n) = file.kdf_iter {
        derived_key(file, n).await?
    } else {
        match file.key {
            AttachmentKey::Main if settings.sqlcipher => key_text(settings.cipher_raw_key, secret)?,
            AttachmentKey::Main | AttachmentKey::Plain => String::new(),
            AttachmentKey::Raw | AttachmentKey::Passphrase => {
                key_text(file.key == AttachmentKey::Raw, &file.secret)?
            }
        }
    };
    let path = snapshot
        .as_ref()
        .map_or(Path::new(&file.path), |tmp| tmp.path());
    let mut uri = reqwest::Url::from_file_path(path).map_err(|_| "Invalid attachment path")?;
    if snapshot.is_some() {
        uri.set_query(Some("mode=ro&immutable=1"));
    } else {
        uri.set_query(Some(if read_only { "mode=ro" } else { "mode=rw" }));
    }
    // An empty key explicitly opts out of inheriting the main encryption.
    sqlx::query("ATTACH DATABASE ? AS ? KEY ?")
        .bind(uri.as_str())
        .bind(&file.schema)
        .bind(key)
        .execute(conn)
        .await
        .map_err(|_| {
            format!(
                "Could not attach schema '{}'. Check its file and encryption settings.",
                file.schema
            )
        })?;
    // The immutable attachment retains an open file descriptor on macOS.
    drop(snapshot);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn direct_kdf_writes_persist_but_custom_snapshots_are_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main.db");
        create(&main, &Default::default(), "").await.unwrap();
        let mut settings = AdapterOptions::default();
        for (name, legacy) in [("live", false), ("legacy", true)] {
            let path = dir.path().join(name);
            let options = AdapterOptions {
                sqlcipher: true,
                cipher_compatibility: legacy.then_some(3),
                cipher_kdf_iter: Some(17000),
                ..Default::default()
            };
            create(&path, &options, "private").await.unwrap();
            let mut db = open(
                SqliteConnectOptions::new().filename(&path),
                &options,
                "private",
                false,
            )
            .await
            .unwrap();
            sqlx::raw_sql("CREATE TABLE t(n INTEGER); INSERT INTO t VALUES(1)")
                .execute(&mut db)
                .await
                .unwrap();
            db.close().await.unwrap();
            settings.sqlite_attachments.push(SqliteAttachment {
                schema: name.into(),
                path: path.to_string_lossy().into_owned(),
                secret: "private".into(),
                key: AttachmentKey::Passphrase,
                kdf_iter: (!legacy).then_some(17000),
                snapshot: legacy.then(|| {
                    serde_json::from_str(r#"{"compatibility":3,"kdfIter":17000}"#).unwrap()
                }),
            });
        }
        let config = || SqliteConnectOptions::new().filename(&main);
        let mut conn = open(config(), &settings, "", false).await.unwrap();
        sqlx::query("UPDATE live.t SET n=2")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(sqlx::query("UPDATE legacy.t SET n=3")
            .execute(&mut conn)
            .await
            .is_err());
        conn.close().await.unwrap();
        let mut conn = open(config(), &settings, "", false).await.unwrap();
        assert_eq!(
            sqlx::query_as::<_, (i64, i64)>("SELECT live.t.n,legacy.t.n FROM live.t,legacy.t")
                .fetch_one(&mut conn)
                .await
                .unwrap(),
            (2, 1)
        );
        conn.close().await.unwrap();
        settings.sqlite_attachments[0].kdf_iter = Some(17001);
        assert!(open(config(), &settings, "", false).await.is_err());
    }
}
