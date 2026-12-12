//! Inspect the actual target while holding a transaction's metadata lock.
//! The session can have a same-named temporary table shadowing the catalog.
use super::super::text_at;
use super::{refuse, Change, Failure, STALE};
use crate::quote_backtick;
use sha2::{Digest, Sha256};
use sqlx::{mysql::MySqlConnection, Executor, Row};
use std::collections::BTreeMap;

const UNSAFE: &str =
    "Grid changes require autocommit, UTF-8 and enabled uniqueness and foreign-key checks";
const TABLE: &str = "MySQL grid changes require an InnoDB base table with a visible primary key";

pub(super) struct Settings {
    session: Vec<String>,
    isolation: String,
    fixed_timezone: bool,
}

fn settings(session: Vec<String>, isolation: &str) -> Result<Settings, Failure> {
    let [autocommit, client, connection, results, foreign, unique, _mode, timezone] =
        session.as_slice()
    else {
        return Err(refuse(UNSAFE));
    };
    if autocommit != "1"
        || foreign != "1"
        || unique != "1"
        || [client, connection, results]
            .iter()
            .any(|name| !matches!(name.as_str(), "utf8" | "utf8mb3" | "utf8mb4"))
    {
        return Err(refuse(UNSAFE));
    }
    let isolation = isolation.replace('-', " ").to_ascii_uppercase();
    if !matches!(
        isolation.as_str(),
        "READ UNCOMMITTED" | "READ COMMITTED" | "REPEATABLE READ" | "SERIALIZABLE"
    ) {
        return Err(refuse("Unknown MySQL transaction isolation"));
    }
    let fixed_timezone =
        timezone.starts_with(['+', '-']) || matches!(timezone.as_str(), "UTC" | "Etc/UTC");
    Ok(Settings {
        session,
        isolation,
        fixed_timezone,
    })
}

pub(super) async fn begin(connection: &mut MySqlConnection) -> Result<Settings, Failure> {
    let row = connection.fetch_one(
        "SELECT @@session.autocommit, @@session.character_set_client, @@session.character_set_connection, \
         @@session.character_set_results, @@session.foreign_key_checks, @@session.unique_checks, \
         @@session.sql_mode, @@session.time_zone"
    ).await.map_err(Failure::from_sqlx)?;
    let values = (0..8)
        .map(|i| text_at(&row, i).ok_or_else(|| refuse(UNSAFE)))
        .collect::<Result<_, _>>()?;
    // MariaDB and older MySQL use tx_isolation.
    let row = connection.fetch_one("SHOW SESSION VARIABLES WHERE Variable_name IN ('transaction_isolation', 'tx_isolation')")
        .await.map_err(Failure::from_sqlx)?;
    let settings = settings(values, &text_at(&row, 1).ok_or_else(|| refuse(STALE))?)?;

    // START TRANSACTION alone implicitly commits a user's transaction. The
    // unscoped SET applies only to the next transaction and fails with 1568
    // if one is already active, including a manual BEGIN with autocommit=1.
    let guard = format!("SET TRANSACTION ISOLATION LEVEL {}", settings.isolation);
    connection
        .execute(guard.as_str())
        .await
        .map_err(Failure::from_sqlx)?;
    connection
        .execute("START TRANSACTION")
        .await
        .map_err(Failure::from_sqlx)?;
    Ok(settings)
}

#[derive(Default)]
pub(super) struct Column {
    pub ty: String,
    pub unsigned: bool,
    pub key: Option<usize>,
    pub auto: bool,
    pub generated: bool,
    pub nullable: bool,
    pub defaulted: bool,
    pub char_limit: u64,
    pub precision: usize,
    pub scale: usize,
    pub temporal_scale: usize,
    pub charset: String,
    pub fixed_timezone: bool,
}

#[derive(Default)]
pub(super) struct Shape {
    pub schema: String,
    pub columns: BTreeMap<String, Column>,
}

pub(super) fn table(change: &Change) -> String {
    format!(
        "{}.{}",
        quote_backtick(&change.namespace),
        quote_backtick(&change.table)
    )
}

const COLUMNS: &str = r#"SELECT
  c.COLUMN_NAME, c.DATA_TYPE, c.COLUMN_TYPE, c.EXTRA, c.IS_NULLABLE,
  CAST(c.COLUMN_DEFAULT IS NOT NULL AS CHAR), CAST(s.SEQ_IN_INDEX AS CHAR),
  CAST(COALESCE(c.CHARACTER_MAXIMUM_LENGTH, 0) AS CHAR),
  CAST(COALESCE(c.NUMERIC_PRECISION, 0) AS CHAR),
  CAST(COALESCE(c.NUMERIC_SCALE, 0) AS CHAR),
  CAST(COALESCE(c.DATETIME_PRECISION, 0) AS CHAR),
  COALESCE(c.CHARACTER_SET_NAME, '')
FROM information_schema.COLUMNS AS c
JOIN information_schema.TABLES AS t
  ON CAST(t.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY)
  AND CAST(t.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
LEFT JOIN information_schema.STATISTICS AS s
  ON s.TABLE_SCHEMA=c.TABLE_SCHEMA AND s.TABLE_NAME=c.TABLE_NAME
  AND CAST(s.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY)
  AND CAST(s.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
  AND s.COLUMN_NAME=c.COLUMN_NAME AND s.INDEX_NAME='PRIMARY'
WHERE c.TABLE_SCHEMA=? AND c.TABLE_NAME=?
  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
  AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
  AND t.ENGINE='InnoDB' AND t.TABLE_TYPE='BASE TABLE'
ORDER BY c.ORDINAL_POSITION LIMIT 4097"#;

pub(super) async fn capture(
    connection: &mut MySqlConnection,
    change: &Change,
    settings: &Settings,
) -> Result<Shape, Failure> {
    let table = table(change);
    // Keep DDL from changing the key or column types between inspection
    // and DML. No row lock or arbitrary user value is needed here.
    connection
        .execute(format!("SELECT * FROM {table} LIMIT 0").as_str())
        .await
        .map_err(Failure::from_sqlx)?;
    let row = connection
        .fetch_one(format!("SHOW CREATE TABLE {table}").as_str())
        .await
        .map_err(Failure::from_sqlx)?;
    let ddl = text_at(&row, 1).ok_or_else(|| refuse(TABLE))?;
    if !ddl.starts_with("CREATE TABLE ") || ddl.len() > 8 * 1024 * 1024 {
        return Err(refuse(TABLE));
    }
    let mut digest = Sha256::new();
    for part in settings.session.iter().chain([&settings.isolation, &ddl]) {
        digest.update((part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    let rows = sqlx::query(COLUMNS)
        .bind(&change.namespace)
        .bind(&change.table)
        .bind(&change.namespace)
        .bind(&change.table)
        .fetch_all(connection)
        .await
        .map_err(Failure::from_sqlx)?;
    if rows.is_empty() || rows.len() > 4096 {
        return Err(refuse(TABLE));
    }
    let mut columns = BTreeMap::new();
    for row in rows {
        let read = |index: usize| {
            row.try_get_unchecked::<String, _>(index)
                .map_err(Failure::from_sqlx)
        };
        let number = |index: usize| read(index)?.parse::<usize>().map_err(|_| refuse(STALE));
        let key = row
            .try_get_unchecked::<Option<String>, _>(6)
            .map_err(Failure::from_sqlx)?
            .map(|s| s.parse::<usize>())
            .transpose()
            .map_err(|_| refuse(STALE))?;
        let extra = read(3)?.to_ascii_lowercase();
        let generated = [
            "virtual generated",
            "stored generated",
            "persistent generated",
        ]
        .iter()
        .any(|flag| extra.contains(flag));
        let spec = Column {
            ty: read(1)?.to_ascii_lowercase(),
            unsigned: read(2)?
                .to_ascii_lowercase()
                .split_ascii_whitespace()
                .any(|s| matches!(s, "unsigned" | "zerofill")),
            key,
            auto: extra.contains("auto_increment"),
            generated,
            nullable: read(4)? == "YES",
            defaulted: read(5)? == "1",
            char_limit: read(7)?.parse().map_err(|_| refuse(STALE))?,
            precision: number(8)?,
            scale: number(9)?,
            temporal_scale: number(10)?,
            charset: read(11)?.to_ascii_lowercase(),
            fixed_timezone: settings.fixed_timezone,
        };
        // A four-byte character returned to a three-byte connection can
        // look like '?', potentially identifying a *different* primary key.
        if settings.session[3] != "utf8mb4"
            && matches!(
                spec.charset.as_str(),
                "utf8mb4" | "utf16" | "utf16le" | "utf32"
            )
            && !matches!(change.action, super::Action::Insert)
        {
            return Err(refuse(
                "Use utf8mb4 results to edit this MySQL table safely",
            ));
        }
        if columns.insert(read(0)?, spec).is_some() {
            return Err(refuse(STALE));
        }
    }
    Ok(Shape {
        schema: format!("{:x}", digest.finalize()),
        columns,
    })
}

#[cfg(test)]
mod tests {
    use super::settings;
    #[test]
    fn rejects_unsafe_session_state_before_beginning_any_transaction() {
        let base = [
            "1",
            "utf8mb4",
            "utf8mb4",
            "utf8mb4",
            "1",
            "1",
            "NO_BACKSLASH_ESCAPES,ANSI_QUOTES",
            "+05:30",
        ]
        .map(String::from)
        .to_vec();
        assert!(
            settings(base.clone(), "REPEATABLE-READ")
                .unwrap()
                .fixed_timezone
        );
        for (index, bad) in [(0, "0"), (1, "latin1"), (3, "binary"), (4, "0"), (5, "0")] {
            let mut values = base.clone();
            values[index] = bad.into();
            assert!(settings(values, "READ-COMMITTED").is_err());
        }
        assert!(settings(base, "READ-COMMITTED; COMMIT").is_err());
    }
}
