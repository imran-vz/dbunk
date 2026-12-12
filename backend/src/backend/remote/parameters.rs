//! Bound values are ephemeral and never interpolated into statement text.
//! A review digest includes the complete ordered list and its NULL markers.
use super::{statement::single_editor_statement, Review};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EncryptedParameter {
    pub sql_type: String,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub value: Option<String>,
}

pub fn validate(sql: &str, params: &[EncryptedParameter]) -> Result<(), String> {
    if params.is_empty() || params.len() > 256 || !single_editor_statement(sql, "SQL Server") {
        return Err("Use one SQL statement with 1 to 256 encrypted parameters".into());
    }
    use sqlparser::{
        dialect::MsSqlDialect,
        tokenizer::{Token, Tokenizer},
    };
    let tokens = Tokenizer::new(&MsSqlDialect {}, sql)
        .tokenize()
        .map_err(|_| "Check the SQL Server parameter markers")?;
    let mut count = 0;
    for token in tokens {
        if let Token::Placeholder(marker) = token {
            if marker != "?" {
                return Err("Use ? markers for encrypted parameters".into());
            }
            count += 1;
        }
    }
    if count != params.len() {
        return Err("Provide one encrypted parameter for each ? marker".into());
    }
    let mut remaining = 1024 * 1024;
    for param in params {
        let value = param.value.as_deref();
        let ty = param.sql_type.as_str();
        remaining = usize::checked_sub(remaining, ty.len() + value.map_or(0, str::len))
            .ok_or("Encrypted parameters exceed 1 MiB")?;
        let valid = match (ty, value) {
            ("int", Some(v)) => v.parse::<i32>().is_ok(),
            ("bigint", Some(v)) => v.parse::<i64>().is_ok(),
            ("bit", Some("true" | "false" | "1" | "0")) => true,
            ("nvarchar" | "varchar" | "uniqueidentifier" | "varbinary", None) => true,
            ("nvarchar", Some(_)) => true,
            ("varchar", Some(v)) => v.is_ascii(),
            ("uniqueidentifier", Some(v)) => v.len() == 36 && uuid::Uuid::parse_str(v).is_ok(),
            ("varbinary", Some(v)) => v
                .strip_prefix("0x")
                .is_some_and(|h| h.len() % 2 == 0 && h.bytes().all(|c| c.is_ascii_hexdigit())),
            _ => false,
        };
        if !valid {
            return Err("Invalid encrypted parameter type, value or NULL. Check the parameters before running.".into());
        }
    }
    Ok(())
}

impl Review {
    pub(super) fn bound(generation: uuid::Uuid, sql: &str, params: &[EncryptedParameter]) -> Self {
        if params.is_empty() {
            return Self::new(generation, sql);
        }
        let mut hash = Sha256::new();
        hash.update(b"\xffdbunk-encrypted-bind-v1");
        let mut field = |value: &str| {
            hash.update(value.len().to_be_bytes());
            hash.update(value.as_bytes());
        };
        field(sql);
        for param in params {
            field(&param.sql_type);
            if let Some(value) = &param.value {
                field("value");
                field(value);
            } else {
                field("null");
            }
        }
        Self {
            generation,
            digest: hash.finalize().into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_review_cannot_authorize_different_parameters_or_a_plain_statement() {
        let generation = uuid::Uuid::new_v4();
        let sql = "INSERT INTO dbo.demo (secret) VALUES (?)";
        let mut p = [EncryptedParameter {
            sql_type: "nvarchar".into(),
            value: Some(String::new()),
        }];
        validate(sql, &p).unwrap();
        let first = Review::bound(generation, sql, &p);
        assert!(first != Review::new(generation, sql));
        p[0].value = None;
        assert!(first != Review::bound(generation, sql, &p));
        p[0].sql_type = "int".into();
        assert!(validate(sql, &p).is_err());
        assert!(serde_json::from_str::<EncryptedParameter>(r#"{"sqlType":"nvarchar"}"#).is_err());
        p[0].value = Some("42".into());
        assert!(validate("SELECT * FROM x WHERE secret = ?", &p).is_ok());
        assert!(validate("SELECT ?; DELETE FROM x", &p).is_err());
    }
}
