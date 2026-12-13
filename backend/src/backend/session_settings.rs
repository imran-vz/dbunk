//! Validated connection-scoped settings. Never accept a SQL fragment from
//! connection metadata or send these batches on a cancellation connection.
use crate::AdapterOptions;

pub(super) use crate::dispatch::transport::mysql_session::mysql;
use crate::dispatch::transport::transaction_isolation;

pub(super) fn sql_server(options: &AdapterOptions) -> Result<String, String> {
    let mut commands = Vec::new();
    if let Some(name) = &options.sql_application_name {
        if name.trim().is_empty()
            || name.chars().any(char::is_control)
            || name.encode_utf16().count() > 128
        {
            return Err("SQL Server application name must fit in 128 UTF-16 units".into());
        }
    }
    if let Some(level) = &options.transaction_isolation {
        commands.push(format!(
            "SET TRANSACTION ISOLATION LEVEL {}",
            transaction_isolation(level, true)?
        ));
    }
    if let Some(ms) = options.sql_lock_timeout_ms {
        if ms > i32::MAX as u32 {
            return Err("SQL Server lock timeout exceeds 2147483647 ms".into());
        }
        commands.push(format!("SET LOCK_TIMEOUT {ms}"));
    }
    if let Some(language) = &options.sql_language {
        if language.trim().is_empty()
            || language.len() > 128
            || !language
                .chars()
                .all(|c| c.is_alphanumeric() || " _-".contains(c))
        {
            return Err("Enter a SQL Server language name".into());
        }
        commands.push(format!("SET LANGUAGE N'{language}'"));
    }
    if let Some(format) = &options.sql_date_format {
        let format = format.to_ascii_lowercase();
        if !matches!(
            format.as_str(),
            "mdy" | "dmy" | "ymd" | "ydm" | "myd" | "dym"
        ) {
            return Err("Use a three-letter date order such as ymd or dmy".into());
        }
        commands.push(format!("SET DATEFORMAT {format}"));
    }
    Ok(commands.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_dialect_specific_and_never_execute_arbitrary_commands() {
        let mut settings = AdapterOptions {
            transaction_isolation: Some("snapshot".into()),
            sql_language: Some("us_english".into()),
            sql_date_format: Some("DMY".into()),
            sql_lock_timeout_ms: Some(0),
            ..Default::default()
        };
        assert!(mysql(&settings).is_err());
        assert_eq!(sql_server(&settings).unwrap(),"SET TRANSACTION ISOLATION LEVEL SNAPSHOT; SET LOCK_TIMEOUT 0; SET LANGUAGE N'us_english'; SET DATEFORMAT dmy");
        settings.sql_language = Some("English'; DELETE FROM t; --".into());
        assert!(sql_server(&settings).is_err());
    }
}
