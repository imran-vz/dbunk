//! File setup is shared by the native probe, interactive session and seed jobs.
//! Creation is an explicit action. A probe or reconnect never creates a file.
use super::development::connections::engine_connections::{
    check_sqlite_file, validate_sqlite_path,
};
use crate::{AdapterOptions, AttachmentKey, SqliteStoredConnection};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, Connection, SqliteConnection};
use std::path::Path;
mod copy;
pub use copy::SqliteCopySource;

pub(super) fn validate(options: &AdapterOptions) -> Result<(), String> {
    if options
        .cipher_compatibility
        .is_some_and(|v| !options.sqlcipher || !(1..=4).contains(&v))
    {
        return Err("Select SQLCipher compatibility 1 through 4 for an encrypted file".into());
    }
    if !options.sqlcipher
        && (options.cipher_raw_key
            || options.cipher_page_size.is_some()
            || options.cipher_plaintext_header_size.is_some()
            || options.cipher_salt.is_some()
            || options.cipher_use_hmac.is_some()
            || options.cipher_kdf_iter.is_some()
            || options.cipher_kdf_hash.is_some()
            || options.cipher_hmac_hash.is_some())
    {
        return Err("Enable SQLCipher before setting encryption options".into());
    }
    if options
        .cipher_page_size
        .is_some_and(|n| !(512..=65536).contains(&n) || !n.is_power_of_two())
    {
        return Err("SQLCipher page size must be a power of two from 512 to 65536".into());
    }
    if options
        .cipher_kdf_iter
        .is_some_and(|n| n == 0 || n > i32::MAX as u32)
    {
        return Err("SQLCipher KDF iterations must be between 1 and 2147483647".into());
    }
    if options.cipher_raw_key && options.cipher_kdf_iter.is_some() {
        return Err("SQLCipher raw keys bypass passphrase iterations".into());
    }
    let header = options.cipher_plaintext_header_size.unwrap_or(0);
    if header != 0 {
        let default_page = if matches!(options.cipher_compatibility, Some(1..=3)) {
            1024
        } else {
            4096
        };
        let page = options.cipher_page_size.unwrap_or(default_page);
        if !header.is_multiple_of(16) || header >= page.saturating_sub(16) {
            return Err(
                "Use a plaintext header in 16-byte blocks smaller than the usable first page"
                    .into(),
            );
        }
        if options.cipher_salt.is_none() && !options.cipher_raw_key {
            return Err("A plaintext header needs an external 16-byte salt".into());
        }
    }
    if let Some(salt) = &options.cipher_salt {
        if header == 0 || salt.len() != 32 || !salt.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(
                "Use 32 hex digits for the salt only with a plaintext SQLCipher header".into(),
            );
        }
    }
    if options.cipher_use_hmac == Some(false) && options.cipher_hmac_hash.is_some() {
        return Err("Remove the HMAC hash when page authentication is off".into());
    }
    if options.sqlite_attachments.len() > 10 {
        return Err("Attach up to ten databases".into());
    }
    let mut names = std::collections::HashSet::from(["main".to_string(), "temp".to_string()]);
    for attachment in &options.sqlite_attachments {
        let name = &attachment.schema;
        if name.trim().is_empty()
            || name.len() > 256
            || name.chars().any(char::is_control)
            || !names.insert(name.to_ascii_lowercase())
        {
            return Err(
                "Attached databases need unique schema names other than main or temp".into(),
            );
        }
        validate_sqlite_path(&attachment.path)?;
    }
    crate::dispatch::transport::busy_timeout(options).map(|_| ())
}

pub(super) fn validate_raw_key(value: &str) -> Result<(), String> {
    if !matches!(value.len(), 64 | 96) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            "Enter 64 hex digits for the key, optionally followed by 32 hex digits of salt".into(),
        );
    }
    Ok(())
}

/// Values are entered separately from the JSON that is saved as metadata.
/// A nonempty submission replaces the entire set so key changes are explicit.
pub(super) fn set_attachment_keys(
    settings: &mut AdapterOptions,
    input: &str,
) -> Result<(), String> {
    if input.is_empty() {
        return Ok(());
    }
    if input.len() > 256 * 1024 {
        return Err("Attachment key input exceeds 256 KiB".into());
    }
    let mut keys: std::collections::HashMap<String, String> = serde_json::from_str(input)
        .map_err(|_| "Enter attachment keys as a JSON object indexed by schema")?;
    for file in settings
        .sqlite_attachments
        .iter_mut()
        .filter(|f| f.needs_key())
    {
        let value = keys
            .remove(&file.schema)
            .ok_or_else(|| format!("Enter the attachment key for schema '{}'", file.schema))?;
        key_text(file.key == AttachmentKey::Raw, &value)?;
        file.secret = value;
    }
    if !keys.is_empty() {
        return Err("Only passphrase and raw attachments accept separate keys".into());
    }
    Ok(())
}

fn key_text(raw: bool, secret: &str) -> Result<String, String> {
    if raw {
        validate_raw_key(secret)?;
        Ok(format!("x'{secret}'"))
    } else if secret.is_empty() || secret.contains('\0') || secret.len() > 4096 {
        Err("Enter a SQLCipher passphrase of 1 to 4096 bytes".into())
    } else {
        Ok(secret.to_owned())
    }
}

// Call only after validation. Every value below is numeric, enumerated or hex.
// The preset must precede overrides, and page size must precede the header.
fn cipher_settings(settings: &AdapterOptions, secret: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(version) = settings.cipher_compatibility {
        out.push(format!("cipher_compatibility = {version}"));
    }
    if let Some(page) = settings.cipher_page_size {
        out.push(format!("cipher_page_size = {page}"));
    }
    if let Some(enabled) = settings.cipher_use_hmac {
        out.push(format!("cipher_use_hmac = {}", u8::from(enabled)));
    }
    if let Some(header) = settings.cipher_plaintext_header_size.filter(|n| *n > 0) {
        if settings.cipher_raw_key && (secret.len() == 96) == settings.cipher_salt.is_some() {
            return Err(
                "Supply the salt once, either after the raw key or in the header salt field".into(),
            );
        }
        out.push(format!("cipher_plaintext_header_size = {header}"));
        if let Some(salt) = &settings.cipher_salt {
            out.push(format!("cipher_salt = \"x'{salt}'\""));
        }
    }
    if let Some(n) = settings.cipher_kdf_iter {
        out.push(format!("kdf_iter = {n}"));
    }
    if let Some(hash) = settings.cipher_kdf_hash {
        out.push(format!(
            "cipher_kdf_algorithm = PBKDF2_HMAC_{}",
            hash.name()
        ));
    }
    if let Some(hash) = settings.cipher_hmac_hash {
        out.push(format!("cipher_hmac_algorithm = HMAC_{}", hash.name()));
    }
    Ok(out)
}

fn configured(
    config: SqliteConnectOptions,
    settings: &AdapterOptions,
    secret: &str,
) -> Result<SqliteConnectOptions, String> {
    validate(settings)?;
    let mut config = crate::dispatch::transport::sqlite_options(config, settings)?;
    if settings.sqlcipher {
        let key = key_text(settings.cipher_raw_key, secret)?;
        // SQLx orders its own cipher pragmas independently. Supply the
        // complete ordered list with the key, before the first page read.
        let mut first = format!("'{}'", key.replace('\'', "''"));
        for setting in cipher_settings(settings, secret)? {
            first.push_str("; PRAGMA ");
            first.push_str(&setting);
        }
        config = config.disable_statement_logging().pragma("key", first);
    }
    Ok(config)
}

pub(super) async fn open(
    config: SqliteConnectOptions,
    settings: &AdapterOptions,
    secret: &str,
    read_only: bool,
) -> Result<SqliteConnection, String> {
    let config = if config.get_filename() == Path::new(":memory:") {
        // The literal :memory: filename already creates a private database.
        // SQLITE_OPEN_MEMORY would also turn ordinary ATTACH paths into
        // empty in-memory databases instead of opening their existing files.
        config.in_memory(false).shared_cache(false).read_only(false)
    } else {
        config
    };
    let options = configured(config, settings, secret)?;
    let mut conn = options.connect().await.map_err(|e| {
        if settings.sqlcipher {
            "Could not unlock the file. Check the SQLCipher key and encryption options.".to_owned()
        } else {
            format!("Could not open the SQLite database: {e}")
        }
    })?;
    if settings.sqlcipher
        || settings
            .sqlite_attachments
            .iter()
            .any(crate::SqliteAttachment::needs_key)
    {
        sqlx::query_scalar::<_, String>("PRAGMA cipher_version")
            .fetch_one(&mut conn)
            .await
            .map_err(|_| "SQLCipher is unavailable")?;
    }
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_master")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "SQLite database is unreadable. Check the file and encryption settings.")?;
    for attachment in &settings.sqlite_attachments {
        check_sqlite_file(&attachment.path).await?;
        let mut uri = reqwest::Url::from_file_path(&attachment.path)
            .map_err(|_| "Invalid attachment path")?;
        uri.query_pairs_mut()
            .append_pair("mode", if read_only { "ro" } else { "rw" });
        // KEY '' explicitly opts a plaintext attachment out of inheritance
        // from an encrypted main database. A wrong key never triggers a retry.
        let key = match attachment.key {
            AttachmentKey::Main if settings.sqlcipher => {
                Some(key_text(settings.cipher_raw_key, secret)?)
            }
            AttachmentKey::Plain if settings.sqlcipher => Some(String::new()),
            AttachmentKey::Main | AttachmentKey::Plain => None,
            AttachmentKey::Raw | AttachmentKey::Passphrase => Some(key_text(
                attachment.key == AttachmentKey::Raw,
                &attachment.secret,
            )?),
        };
        let statement = if key.is_some() {
            "ATTACH DATABASE ? AS ? KEY ?"
        } else {
            "ATTACH DATABASE ? AS ?"
        };
        let mut query = sqlx::query(statement)
            .bind(uri.as_str())
            .bind(&attachment.schema);
        if let Some(key) = key {
            query = query.bind(key);
        }
        query.execute(&mut conn).await.map_err(|_| {
            format!(
                "Could not attach schema '{}'. Check its file and encryption settings.",
                attachment.schema
            )
        })?;
    }
    Ok(conn)
}

pub(super) async fn probe(c: &SqliteStoredConnection) -> Result<(), String> {
    let config = SqliteConnectOptions::new()
        .filename(&c.database)
        .create_if_missing(false)
        .read_only(true)
        .foreign_keys(c.options.foreign_keys.unwrap_or(false));
    let conn = open(config, &c.options, &c.password, true).await?;
    conn.close()
        .await
        .map_err(|_| "SQLite file could not be closed".into())
}

async fn create(path: &Path, settings: &AdapterOptions, password: &str) -> Result<(), String> {
    create_from(path, settings, password, None).await
}

async fn create_from(
    path: &Path,
    settings: &AdapterOptions,
    password: &str,
    source: Option<SqliteCopySource>,
) -> Result<(), String> {
    if path
        .try_exists()
        .map_err(|_| "Cannot inspect the database path")?
    {
        return Err("Choose a new file. The destination already exists".into());
    }
    let parent = path.parent().ok_or("Choose a file inside a directory")?;
    let temp = tempfile::Builder::new()
        .prefix(".dbunk-create-")
        .tempfile_in(parent)
        .map_err(|_| "Cannot create a file in this directory")?;
    let config = SqliteConnectOptions::new()
        .filename(temp.path())
        .create_if_missing(false);
    if let Some(source) = source {
        copy::snapshot(config, settings, password, source).await?;
    } else {
        let mut conn = open(config, settings, password, false).await?;
        sqlx::query("VACUUM main")
            .execute(&mut conn)
            .await
            .map_err(|_| "Could not initialize the SQLite file")?;
        conn.close()
            .await
            .map_err(|_| "Could not close the new file")?;
    }
    temp.as_file()
        .sync_all()
        .map_err(|_| "Could not flush the new file")?;
    temp.persist_noclobber(path)
        .map_err(|_| "Could not publish the database without overwriting an existing file")?;
    Ok(())
}

impl super::Backend {
    /// Run only when the user explicitly requested a new database.
    pub async fn create_sqlite_database(
        &self,
        form: super::DevelopmentSqliteConnection,
        password: String,
    ) -> Result<(), String> {
        self.create_sqlite_with_keys(form, password, String::new())
            .await
    }

    pub async fn create_sqlite_with_keys(
        &self,
        form: super::DevelopmentSqliteConnection,
        password: String,
        keys: String,
    ) -> Result<(), String> {
        self.create_sqlite_from(form, password, keys, None).await
    }

    /// Source credentials are used only while creating this file. They never
    /// become part of the destination profile or the SQL history.
    pub async fn create_sqlite_from(
        &self,
        mut form: super::DevelopmentSqliteConnection,
        password: String,
        keys: String,
        source: Option<SqliteCopySource>,
    ) -> Result<(), String> {
        set_attachment_keys(&mut form.options, &keys)?;
        if self.development()?.kind() != super::NativeProfileKind::GeneralPostgres || form.read_only
        {
            return Err("Creating a database needs a writable local profile".into());
        }
        validate_sqlite_path(&form.path)?;
        let path = Path::new(&form.path);
        if source.is_some() {
            create_from(path, &form.options, &password, source).await
        } else {
            create(path, &form.options, &password).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cipher_overrides_survive_reopen_and_cannot_be_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.db");
        let settings = AdapterOptions {
            sqlcipher: true,
            cipher_compatibility: Some(4),
            cipher_page_size: Some(8192),
            cipher_kdf_iter: Some(270000),
            cipher_kdf_hash: Some(crate::CipherHash::Sha256),
            cipher_hmac_hash: Some(crate::CipherHash::Sha256),
            ..Default::default()
        };
        create(&path, &settings, "custom").await.unwrap();
        let config = || SqliteConnectOptions::new().filename(&path).read_only(true);
        let mut db = open(config(), &settings, "custom", true).await.unwrap();
        for (pragma, expected) in [
            ("cipher_page_size", "8192"),
            ("kdf_iter", "270000"),
            ("cipher_kdf_algorithm", "PBKDF2_HMAC_SHA256"),
            ("cipher_hmac_algorithm", "HMAC_SHA256"),
        ] {
            let value: String = sqlx::query_scalar(&format!("PRAGMA {pragma}"))
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert_eq!(value, expected);
        }
        db.close().await.unwrap();
        let wrong = AdapterOptions {
            cipher_kdf_iter: None,
            ..settings
        };
        assert!(open(config(), &wrong, "custom", true).await.is_err());
    }

    #[tokio::test]
    async fn public_header_requires_the_original_external_salt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ios.sqlite");
        let mut opts = AdapterOptions {
            sqlcipher: true,
            cipher_plaintext_header_size: Some(32),
            ..Default::default()
        };
        assert!(validate(&opts).is_err());
        opts.cipher_salt = Some("5f".repeat(16));
        create(&path, &opts, "test-passphrase").await.unwrap();
        assert!(std::fs::read(&path)
            .unwrap()
            .starts_with(b"SQLite format 3\0"));
        let config = || SqliteConnectOptions::new().filename(&path);
        let mut conn = open(config(), &opts, "test-passphrase", false)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE secret_records(id INTEGER)")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        let mut reopened = open(config(), &opts, "test-passphrase", true)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM secret_records")
            .fetch_all(&mut reopened)
            .await
            .unwrap();
        reopened.close().await.unwrap();
        opts.cipher_salt = Some("61".repeat(16));
        assert!(open(config(), &opts, "test-passphrase", true)
            .await
            .is_err());
        opts.cipher_plaintext_header_size = Some(33);
        assert!(validate(&opts).is_err());
    }

    #[tokio::test]
    async fn legacy_hmac_override_is_explicit_and_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let mut options = AdapterOptions {
            sqlcipher: true,
            cipher_use_hmac: Some(false),
            ..Default::default()
        };
        create(&path, &options, "legacy").await.unwrap();
        let config = || SqliteConnectOptions::new().filename(&path);
        let mut conn = open(config(), &options, "legacy", true).await.unwrap();
        let hmac: String = sqlx::query_scalar("PRAGMA cipher_use_hmac")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(hmac, "0");
        conn.close().await.unwrap();
        options.cipher_use_hmac = None;
        assert!(open(config(), &options, "legacy", true).await.is_err());
    }

    #[tokio::test]
    async fn hex_keys_use_the_supplied_bytes_and_optional_salt() {
        let dir = tempfile::tempdir().unwrap();
        let settings = AdapterOptions {
            sqlcipher: true,
            cipher_raw_key: true,
            ..Default::default()
        };
        for n in [32, 48] {
            let path = dir.path().join(format!("raw-{n}.db"));
            let key = "ab".repeat(n);
            create(&path, &settings, &key).await.unwrap();
            if n == 48 {
                assert_eq!(&std::fs::read(&path).unwrap()[..16], &[0xab; 16]);
            }
            let config = || SqliteConnectOptions::new().filename(&path).read_only(true);
            open(config(), &settings, &key, true)
                .await
                .unwrap()
                .close()
                .await
                .unwrap();
            assert!(open(config(), &settings, &"cd".repeat(n), true)
                .await
                .is_err());
        }
        assert!(validate_raw_key(&"z".repeat(64)).is_err());
        assert!(validate_raw_key(&"0".repeat(65)).is_err());
    }

    #[tokio::test]
    async fn encrypted_creation_is_exclusive_and_wrong_keys_do_not_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault.db");
        let settings = AdapterOptions {
            sqlcipher: true,
            cipher_compatibility: Some(4),
            ..Default::default()
        };
        let key = "sample ' key; with unicode 🐘";
        create(&path, &settings, key).await.unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.len() >= 512 && !bytes.starts_with(b"SQLite format"));
        assert!(create(&path, &settings, "other").await.is_err());
        let config = || SqliteConnectOptions::new().filename(&path).read_only(true);
        assert!(open(config(), &settings, "wrong", true).await.is_err());
        assert!(open(config(), &AdapterOptions::default(), "", true)
            .await
            .is_err());
        open(config(), &settings, key, true)
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
        assert_eq!(bytes, std::fs::read(path).unwrap());
    }

    #[tokio::test]
    async fn encrypted_attachments_use_the_main_passphrase_without_plaintext_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main.db");
        let extra = dir.path().join("archive.db");
        let mut settings = AdapterOptions {
            sqlcipher: true,
            ..Default::default()
        };
        create(&main, &settings, "test passphrase").await.unwrap();
        create(&extra, &settings, "test passphrase").await.unwrap();
        settings.sqlite_attachments.push(crate::SqliteAttachment {
            schema: "archive".into(),
            path: extra.to_str().unwrap().into(),
            ..Default::default()
        });
        let config = || SqliteConnectOptions::new().filename(&main);
        let mut conn = open(config(), &settings, "test passphrase", false)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE archive.entries(id INTEGER)")
            .execute(&mut conn)
            .await
            .unwrap();
        conn.close().await.unwrap();
        let plain = SqliteConnectOptions::new().filename(extra);
        assert!(open(plain, &AdapterOptions::default(), "", false)
            .await
            .is_err());
        let mut conn = open(config(), &settings, "test passphrase", true)
            .await
            .unwrap();
        sqlx::query("SELECT id FROM archive.entries")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn separate_raw_and_plain_files_open_with_an_encrypted_main() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main.db");
        let plain = dir.path().join("plain.db");
        let raw = dir.path().join("private.db");
        let mut settings = AdapterOptions {
            sqlcipher: true,
            ..Default::default()
        };
        create(&main, &settings, "main password").await.unwrap();
        create(&plain, &AdapterOptions::default(), "")
            .await
            .unwrap();
        let raw_key = "a1".repeat(32);
        create(
            &raw,
            &AdapterOptions {
                cipher_raw_key: true,
                ..settings.clone()
            },
            &raw_key,
        )
        .await
        .unwrap();
        settings.sqlite_attachments = vec![
            crate::SqliteAttachment {
                schema: "private".into(),
                path: raw.to_string_lossy().into_owned(),
                key: AttachmentKey::Raw,
                ..Default::default()
            },
            crate::SqliteAttachment {
                schema: "public".into(),
                path: plain.to_string_lossy().into_owned(),
                key: AttachmentKey::Plain,
                ..Default::default()
            },
        ];
        let config = || SqliteConnectOptions::new().filename(&main);
        assert!(set_attachment_keys(&mut settings, r#"{"private":"short"}"#).is_err());
        let keys = |key: &str| serde_json::json!({"private":key}).to_string();
        set_attachment_keys(&mut settings, &keys(&"11".repeat(32))).unwrap();
        assert!(open(config(), &settings, "main password", false)
            .await
            .is_err());
        set_attachment_keys(&mut settings, &keys(&raw_key)).unwrap();
        let mut conn = open(config(), &settings, "main password", false)
            .await
            .unwrap();
        for schema in ["private", "public"] {
            sqlx::query(&format!("CREATE TABLE {schema}.entries(id INTEGER)"))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        conn.close().await.unwrap();
        let mut conn = open(config(), &settings, "main password", true)
            .await
            .unwrap();
        assert!(sqlx::query("INSERT INTO private.entries VALUES(1)")
            .execute(&mut conn)
            .await
            .is_err());
        sqlx::query("SELECT * FROM public.entries JOIN private.entries USING(id)")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn attachments_are_existing_files_with_read_only_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("a.db");
        let second = dir.path().join("second file.db");
        let mut options = AdapterOptions::default();
        create(&main, &options, "").await.unwrap();
        options.sqlite_attachments.push(crate::SqliteAttachment {
            schema: "archive".into(),
            path: second.to_str().unwrap().into(),
            ..Default::default()
        });
        let config = || SqliteConnectOptions::new().filename(&main).read_only(true);
        assert!(open(config(), &options, "", true).await.is_err());
        assert!(!second.exists());
        create(&second, &AdapterOptions::default(), "")
            .await
            .unwrap();
        let mut conn = open(config(), &options, "", true).await.unwrap();
        sqlx::query("SELECT * FROM archive.sqlite_master")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert!(sqlx::query("CREATE TABLE archive.t (n)")
            .execute(&mut conn)
            .await
            .is_err());
    }
}
