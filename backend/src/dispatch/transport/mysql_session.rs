//! Session policy for native MySQL and compatibility connections. Apply it
//! only on the authenticated data socket, never a cancellation connection.
use crate::{AdapterOptions, MySqlStoredConnection};
use sqlx::{AnyConnection, ColumnIndex, Connection, Database, Decode, Executor, Row};

pub(crate) fn mysql(options: &AdapterOptions) -> Result<Vec<String>, String> {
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
            super::transaction_isolation(level, false)?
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

pub(crate) fn message(error: &sqlx::Error) -> String {
    match error {
        // The driver includes both the MySQL error number and SQLSTATE.
        sqlx::Error::Database(error) => error.to_string(),
        sqlx::Error::Io(error) => format!("Connection lost: {error}"),
        error => error.to_string(),
    }
}

// A server rejecting the selected variable must fail setup. Trying both
// variables can mask a permissions error or disable a requested timeout.
fn statement_timeout(ms: u32, version: &str) -> String {
    if version.to_ascii_lowercase().contains("mariadb") {
        format!(
            "SET SESSION max_statement_time = {}.{:03}",
            ms / 1000,
            ms % 1000
        )
    } else {
        format!("SET SESSION max_execution_time = {ms}")
    }
}

pub(crate) async fn configure_mysql<C: Connection>(
    connection: &mut C,
    settings: &AdapterOptions,
    read_only: bool,
) -> Result<(), String>
where
    for<'c> &'c mut C: Executor<'c, Database = C::Database>,
    usize: ColumnIndex<<C::Database as Database>::Row>,
    for<'r> String: Decode<'r, C::Database>,
{
    for sql in mysql(settings)? {
        connection
            .execute(sql.as_str())
            .await
            .map_err(|e| message(&e))?;
    }
    if let Some(ms) = settings.mysql_statement_timeout_ms {
        let row = connection
            .fetch_one("SELECT VERSION()")
            .await
            .map_err(|e| message(&e))?;
        // The text protocol can mark VERSION() as binary. Check the actual
        // bytes as UTF-8 just as the native catalog reader does.
        let version: String = row
            .try_get_unchecked(0usize)
            .map_err(|_| "Could not identify MySQL server")?;
        let command = statement_timeout(ms, &version);
        connection
            .execute(command.as_str())
            .await
            .map_err(|e| message(&e))?;
    }
    if read_only {
        connection
            .execute("SET SESSION TRANSACTION READ ONLY")
            .await
            .map_err(|e| message(&e))?;
    }
    Ok(())
}

pub(crate) async fn configure_mysql_compat(
    conn: &mut AnyConnection,
    profile: &MySqlStoredConnection,
) -> Result<(), String> {
    configure_mysql(conn, &profile.options, profile.read_only).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_version_selects_timeout_units_and_preserves_explicit_zero() {
        assert_eq!(
            statement_timeout(1205, "8.4.0"),
            "SET SESSION max_execution_time = 1205"
        );
        assert_eq!(
            statement_timeout(1205, "5.5.5-11.4.0-MariaDB"),
            "SET SESSION max_statement_time = 1.205"
        );
        assert_eq!(
            statement_timeout(7, "11.4.0-mariadb"),
            "SET SESSION max_statement_time = 0.007"
        );
        assert_eq!(
            statement_timeout(0, "11.4.0-MariaDB"),
            "SET SESSION max_statement_time = 0.000"
        );
        assert_eq!(
            statement_timeout(0, "8.4.0"),
            "SET SESSION max_execution_time = 0"
        );
    }

    #[test]
    fn mysql_startup_rejects_fragments_and_invalid_timeouts_before_dispatch() {
        let mut options = AdapterOptions {
            mysql_sql_mode: Some("STRICT_TRANS_TABLES'; SELECT 2; --".into()),
            ..Default::default()
        };
        assert!(mysql(&options).is_err());
        options.mysql_sql_mode = Some("ANSI_QUOTES, STRICT_TRANS_TABLES".into());
        options.transaction_isolation = Some("read-committed".into());
        options.mysql_net_read_timeout_secs = Some(45);
        options.mysql_wait_timeout_secs = Some(90);
        assert_eq!(
            mysql(&options).unwrap(),
            [
                "SET SESSION sql_mode = 'ANSI_QUOTES,STRICT_TRANS_TABLES'",
                "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
                "SET SESSION net_read_timeout = 45",
                "SET SESSION wait_timeout = 90",
            ]
        );
        options.mysql_net_write_timeout_secs = Some(0);
        assert!(mysql(&options).is_err());
        options.mysql_net_write_timeout_secs = Some(15);
        options.mysql_connect_timeout_ms = Some(99);
        assert!(mysql(&options).is_err());
    }
}
