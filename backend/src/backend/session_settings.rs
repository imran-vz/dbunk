//! Validated connection-scoped settings. Never accept a SQL fragment from
//! connection metadata or send these batches on a cancellation connection.
use crate::AdapterOptions;

fn isolation(value: &str, tds: bool) -> Result<&'static str, String> {
    let level = value.trim().replace(['-', '_'], " ").to_ascii_uppercase();
    match level.as_str() {
        "READ COMMITTED" => Ok("READ COMMITTED"),
        "READ UNCOMMITTED" => Ok("READ UNCOMMITTED"),
        "REPEATABLE READ" => Ok("REPEATABLE READ"),
        "SERIALIZABLE" => Ok("SERIALIZABLE"),
        "SNAPSHOT" if tds => Ok("SNAPSHOT"),
        _ => Err("Use READ COMMITTED, READ UNCOMMITTED, REPEATABLE READ, SERIALIZABLE or SQL Server SNAPSHOT".into()),
    }
}

pub(super) fn mysql(options: &AdapterOptions) -> Result<Vec<String>, String> {
    let mut commands = Vec::new();
    if let Some(modes) = &options.mysql_sql_mode {
        if modes.len() > 1024
            || !modes.split(',').all(|s| {
                !s.trim().is_empty()
                    && s.trim()
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err("Use comma-separated MySQL SQL mode names".into());
        }
        let modes = modes
            .split(',')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(",");
        commands.push(format!("SET SESSION sql_mode = '{modes}'"));
    }
    if let Some(level) = &options.transaction_isolation {
        commands.push(format!(
            "SET SESSION TRANSACTION ISOLATION LEVEL {}",
            isolation(level, false)?
        ));
    }
    if let Some(seconds) = options.mysql_lock_wait_secs {
        if !(1..=1_073_741_824).contains(&seconds) {
            return Err("InnoDB lock wait timeout must be 1 to 1073741824 seconds".into());
        }
        commands.push(format!("SET SESSION innodb_lock_wait_timeout = {seconds}"));
    }
    for (name, value, max) in [
        (
            "net_read_timeout",
            options.mysql_net_read_timeout_secs,
            31536000,
        ),
        (
            "net_write_timeout",
            options.mysql_net_write_timeout_secs,
            31536000,
        ),
        ("wait_timeout", options.mysql_wait_timeout_secs, 31536000),
    ] {
        if let Some(seconds) = value {
            if !(1..=max).contains(&seconds) {
                return Err(format!("MySQL {name} must be 1 to {max} seconds"));
            }
            commands.push(format!("SET SESSION {name} = {seconds}"));
        }
    }
    if options
        .mysql_connect_timeout_ms
        .is_some_and(|n| !(100..=120000).contains(&n))
    {
        return Err("MySQL connect timeout must be 100 to 120000 ms".into());
    }
    Ok(commands)
}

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
            isolation(level, true)?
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
        settings.transaction_isolation = Some("read-committed".into());
        settings.mysql_sql_mode = Some("ANSI_QUOTES, STRICT_TRANS_TABLES".into());
        assert_eq!(
            mysql(&settings).unwrap(),
            [
                "SET SESSION sql_mode = 'ANSI_QUOTES,STRICT_TRANS_TABLES'",
                "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED"
            ]
        );
        settings.mysql_sql_mode = Some("STRICT_TRANS_TABLES'; SELECT 2; --".into());
        assert!(mysql(&settings).is_err());
    }
}
