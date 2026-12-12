//! The wire is always utf8mb4 for these profiles. Scope legacy expression
//! semantics to the user's script so metadata casts, identifiers, grid
//! predicates and export values are all processed in UTF-8.
use super::{text_at, Failure, MySqlSessionError};
use crate::dispatch::transport::{mysql_encoding, mysql_legacy_charset, MySqlEncoding};
use sqlx::{mysql::MySqlConnection, Executor, Row};
use std::collections::BTreeSet;

const LOSS: &str = "Text cannot round-trip through this MySQL character set. Use utf8mb4";
const STRICT: &str = "Legacy MySQL character sets require STRICT_TRANS_TABLES or STRICT_ALL_TABLES";
const ENCODING: &str = "MySQL did not activate the selected character set and collation";

fn refuse(message: &str) -> Failure {
    Failure::Request(MySqlSessionError::Database(message.to_owned()))
}

pub(in crate::backend::mysql_sessions) struct Legacy {
    charset: String,
    collation: Option<String>,
}

impl Legacy {
    pub(super) async fn configure(
        db: &mut MySqlConnection,
        options: &crate::AdapterOptions,
    ) -> Result<Option<Self>, String> {
        let MySqlEncoding::Legacy { charset, collation } = mysql_encoding(options)? else {
            return Ok(None);
        };
        let legacy = Self { charset, collation };
        legacy.activate(db).await.map_err(|err| match err {
            Failure::Request(error) => error.to_string(),
            Failure::Fatal(reason) => reason,
        })?;
        db.execute("SET NAMES utf8mb4")
            .await
            .map_err(|_| ENCODING)?;
        Ok(Some(legacy))
    }

    async fn activate(&self, db: &mut MySqlConnection) -> Result<(), Failure> {
        let command = match &self.collation {
            Some(collation) => format!("SET SESSION collation_connection = '{collation}'"),
            None => format!("SET SESSION character_set_connection = '{}'", self.charset),
        };
        db.execute(command.as_str())
            .await
            .map_err(Failure::from_sqlx)?;
        let row = db.fetch_one("SELECT @@character_set_client, @@character_set_connection, @@character_set_results, @@collation_connection, @@SESSION.sql_mode").await.map_err(Failure::from_sqlx)?;
        if text_at(&row, 0).as_deref() != Some("utf8mb4")
            || text_at(&row, 2).as_deref() != Some("utf8mb4")
            || text_at(&row, 1).as_deref() != Some(self.charset.as_str())
            || self
                .collation
                .as_ref()
                .is_some_and(|name| text_at(&row, 3).as_ref() != Some(name))
        {
            return Err(refuse(ENCODING));
        }
        if !text_at(&row, 4).is_some_and(|modes| {
            modes
                .split(',')
                .any(|mode| matches!(mode, "STRICT_TRANS_TABLES" | "STRICT_ALL_TABLES"))
        }) {
            return Err(refuse(STRICT));
        }
        Ok(())
    }

    pub(super) async fn enter(&self, db: &mut MySqlConnection, sql: &str) -> Result<(), Failure> {
        let mut chars = Repertoire::default();
        chars.include(sql, &self.charset)?;
        chars.verify(db, &self.charset).await?;
        match self.activate(db).await {
            Err(error @ Failure::Request(_)) => {
                Self::restore(db).await?;
                Err(error)
            }
            result => result,
        }
    }

    pub(super) async fn restore(db: &mut MySqlConnection) -> Result<(), Failure> {
        db.execute("SET NAMES utf8mb4").await.map_err(|_| Failure::Fatal(
            "Could not restore MySQL UTF-8 settings. Check the statement outcome before retrying".into()
        ))?;
        Ok(())
    }
}

/// Only the distinct non-ASCII code points are needed for stateless
/// repertoires. Never interpolate the text or send the whole document twice.
#[derive(Default)]
pub(super) struct Repertoire(BTreeSet<char>);

impl Repertoire {
    pub(super) fn include(&mut self, text: &str, charset: &str) -> Result<(), Failure> {
        let multi = crate::dispatch::transport::mysql_multibyte_legacy(charset);
        for ch in text.chars().filter(|c| !c.is_ascii()) {
            self.0.insert(ch);
            if !multi && self.0.len() > 256 {
                return Err(refuse(LOSS));
            }
            if self.0.len() > 65536 {
                return Err(refuse(
                    "Split the batch to check up to 65,536 distinct non-ASCII characters at a time",
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn verify(
        self,
        db: &mut MySqlConnection,
        charset: &str,
    ) -> Result<(), Failure> {
        if self.0.is_empty() {
            return Ok(());
        }
        if !mysql_legacy_charset(charset) || charset == "ascii" {
            return Err(refuse(LOSS));
        }
        let text: String = self.0.into_iter().collect();
        let query = format!("SELECT CAST(CONVERT(CONVERT(CONVERT(? USING utf8mb4) USING {charset}) USING utf8mb4) AS BINARY)");
        let row = sqlx::query(&query)
            .bind(text.as_bytes())
            .fetch_one(db)
            .await
            .map_err(Failure::from_sqlx)?;
        let actual = row
            .try_get_unchecked::<Option<Vec<u8>>, _>(0)
            .map_err(Failure::from_sqlx)?;
        if actual.as_deref() != Some(text.as_bytes()) {
            return Err(refuse(LOSS));
        }
        Ok(())
    }
}
