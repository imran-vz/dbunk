//! One table read over the text protocol. Do not use display clipping,
//! paginated scans, a second data connection, or a reconnect on failure.
use super::*;
use crate::backend::mysql_sessions::rows::{cell_kind, CellKind};
use crate::backend::result_files::Cancellation;
use crate::backend::table_stream::Sink;
use sqlx::{Decode, MySql, TypeInfo, ValueRef};
use tokio::sync::{oneshot, Notify};
use tokio::time::{sleep, timeout, Duration};

const LARGE: &str = "A table export row exceeds 16 MiB";
const CHANGED: &str = "The MySQL columns changed during export. Reload the table";
const INVALID: &str = "MySQL did not return an exact UTF-8 value for export";
const STOPPED: &str = "The MySQL export could not stop cleanly. The connection was closed";

fn refused(message: impl Into<String>) -> Failure {
    Failure::Request(MySqlSessionError::Database(message.into()))
}

fn cancelled() -> Failure {
    Failure::Request(MySqlSessionError::Cancelled)
}

async fn wait_for_cancel(token: &Cancellation) {
    while !token.is_cancelled() {
        sleep(Duration::from_millis(50)).await;
    }
}

impl Worker {
    pub(super) async fn export(
        &mut self,
        database: &str,
        table: &str,
        sink: Sink,
        mut stopped: watch::Receiver<bool>,
        reply: &oneshot::Sender<Result<Reply, MySqlSessionError>>,
    ) -> Result<Reply, Failure> {
        let token = sink.cancellation();
        let failed = Notify::new();
        let source = produce(&mut self.connection, database, table, sink, &failed);
        tokio::pin!(source);
        let interrupted = tokio::select! {
            biased;
            _ = stopped.wait_for(|stop| *stop) => true,
            _ = async {
                while !reply.is_closed() && !token.is_cancelled() {
                    sleep(Duration::from_millis(50)).await;
                }
            } => true,
            _ = failed.notified() => false,
            result = &mut source => return result,
        };
        if interrupted {
            token.cancel();
        }
        // Keep polling the original stream to a terminal packet. Dropping a
        // partially read MySQL packet could corrupt the next request. The
        // worker cannot start another request until the kill also finishes.
        let (options, thread) = &self.kill;
        let (result, _) = tokio::join!(
            timeout(METADATA_KILL_GRACE, &mut source),
            timeout(KILL_TIMEOUT, kill_query(options, *thread)),
        );
        match result {
            Err(_) => Err(Failure::Fatal(STOPPED.into())),
            Ok(Err(fatal @ Failure::Fatal(_))) => Err(fatal),
            Ok(_) if interrupted => Err(cancelled()),
            Ok(result) => result,
        }
    }
}

async fn check_charset(db: &mut MySqlConnection) -> Result<(), Failure> {
    // SET NAMES is allowed in the SQL editor. Neither lossy conversion
    // nor a client encoding that can reinterpret quoted names is safe.
    let variables = db.fetch_all("SHOW SESSION VARIABLES WHERE Variable_name IN ('character_set_client','character_set_connection','character_set_results')")
        .await.map_err(Failure::from_sqlx)?;
    if variables.len() != 3
        || variables
            .iter()
            .any(|row| text_at(row, 1).as_deref() != Some("utf8mb4"))
    {
        return Err(refused(
            "Use utf8mb4 for MySQL client, connection and result character sets before export",
        ));
    }
    Ok(())
}

#[derive(PartialEq)]
struct Field {
    name: String,
    declared: String,
    collation: Option<String>,
}

/// SELECT * hides INVISIBLE columns, even when one is the primary key.
/// Pin the named projection and detect additions or changes before publishing.
async fn fields(db: &mut MySqlConnection, table: &str) -> Result<Vec<Field>, Failure> {
    let metadata = db
        .fetch_all(format!("SHOW FULL COLUMNS FROM {table}").as_str())
        .await
        .map_err(Failure::from_sqlx)?;
    if metadata.is_empty() || metadata.len() > 4096 {
        return Err(refused(CHANGED));
    }
    metadata
        .into_iter()
        .map(|row| {
            Ok(Field {
                name: text_at(&row, 0).ok_or_else(|| refused(CHANGED))?,
                declared: text_at(&row, 1).ok_or_else(|| refused(CHANGED))?,
                collation: if row.try_get_raw(2).map_err(Failure::from_sqlx)?.is_null() {
                    None
                } else {
                    Some(text_at(&row, 2).ok_or_else(|| refused(CHANGED))?)
                },
            })
        })
        .collect()
}

fn value(data: &[u8], kind: CellKind, remaining: usize) -> Result<String, Failure> {
    match kind {
        CellKind::Text if data.len() <= remaining => std::str::from_utf8(data)
            .map(str::to_owned)
            .map_err(|_| refused(INVALID)),
        CellKind::Bytes | CellKind::Hex
            if data.len().saturating_mul(2).saturating_add(2) <= remaining =>
        {
            Ok(crate::bytes_to_hex(data))
        }
        CellKind::Bit if (1..=8).contains(&data.len()) => Ok(data
            .iter()
            .fold(0u64, |n, b| (n << 8) | u64::from(*b))
            .to_string()),
        CellKind::Bit => Err(refused("Invalid MySQL BIT value")),
        _ => Err(refused(LARGE)),
    }
}

fn values(row: &MySqlRow, kinds: &[CellKind]) -> Result<Vec<Option<String>>, Failure> {
    if row.len() != kinds.len() {
        return Err(refused(CHANGED));
    }
    let mut remaining = (16usize * 1024 * 1024)
        .checked_sub(row.len() * std::mem::size_of::<Option<String>>())
        .ok_or_else(|| refused(LARGE))?;
    let mut cells = Vec::with_capacity(row.len());
    for (i, &kind) in kinds.iter().enumerate() {
        let raw = row.try_get_raw(i).map_err(Failure::from_sqlx)?;
        if raw.is_null() {
            cells.push(None);
            continue;
        }
        let bytes = <&[u8] as Decode<MySql>>::decode(raw).map_err(|_| refused(INVALID))?;
        let rendered = value(bytes, kind, remaining)?;
        remaining = remaining
            .checked_sub(rendered.len())
            .ok_or_else(|| refused(LARGE))?;
        cells.push(Some(rendered));
    }
    Ok(cells)
}

async fn produce(
    db: &mut MySqlConnection,
    database: &str,
    table: &str,
    sink: Sink,
    failed: &Notify,
) -> Result<Reply, Failure> {
    let token = sink.cancellation();
    if sink.cancelled() {
        return Err(cancelled());
    }
    check_charset(db).await?;
    let table = format!("{}.{}", quote_backtick(database), quote_backtick(table));
    // An explicit maximum overrides the session's SQL_SELECT_LIMIT. Prepare
    // only for the header, including an empty table. Execute exactly once.
    let metadata = fields(db, &table).await?;
    let names: Vec<_> = metadata.iter().map(|f| f.name.clone()).collect();
    crate::backend::table_stream::validate(&names).map_err(refused)?;
    let projection = names
        .iter()
        .map(|name| quote_backtick(name))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {projection} FROM {table} LIMIT 18446744073709551615");
    if sink.cancelled() {
        return Err(cancelled());
    }
    let description = db.describe(&sql).await.map_err(Failure::from_sqlx)?;
    if sink.cancelled() {
        return Err(cancelled());
    }
    let columns = description.columns();
    if columns.len() != names.len() || columns.iter().zip(&names).any(|(c, name)| c.name() != name)
    {
        return Err(refused(CHANGED));
    }
    let kinds: Vec<_> = columns
        .iter()
        .zip(&metadata)
        .map(|(column, field)| {
            // A TEXT column with a binary collation also carries the BINARY flag.
            match cell_kind(column.type_info().name()) {
                CellKind::Bytes if field.collation.is_some() => CellKind::Text,
                kind => kind,
            }
        })
        .collect();
    let mut writer = sink.start(names).map_err(refused)?;
    if writer.cancelled() {
        return Err(cancelled());
    }
    let mut stream = (&mut *db).fetch(sql.as_str());
    let mut failure = None;
    let mut first = true;
    let matches_header = |actual: &[sqlx::mysql::MySqlColumn]| {
        actual.len() == columns.len()
            && actual
                .iter()
                .zip(columns)
                .all(|(a, b)| a.name() == b.name() && a.type_info() == b.type_info())
    };
    loop {
        let row = match stream.try_next().await {
            Ok(None) => break,
            Ok(Some(row)) => row,
            Err(error) if is_fatal(&error) => return Err(Failure::from_sqlx(error)),
            Err(error) => return Err(failure.unwrap_or_else(|| Failure::from_sqlx(error))),
        };
        if failure.is_some() {
            continue;
        }
        let sent = async {
            if writer.cancelled() {
                return Err(cancelled());
            }
            if first {
                first = false;
                if !matches_header(row.columns()) {
                    return Err(refused(CHANGED));
                }
            }
            let cells = values(&row, &kinds)?;
            tokio::select! {
                biased;
                result = writer.push(cells) => result.map_err(refused),
                _ = wait_for_cancel(&token) => Err(cancelled()),
            }
        }
        .await;
        if let Err(error) = sent {
            failure = Some(error);
            failed.notify_one();
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    drop(stream);
    if writer.cancelled() {
        return Err(cancelled());
    }
    // An empty result has no row carrying the metadata from COM_QUERY.
    // Check that the prepared header is still current before emitting it.
    if first
        && !matches_header(
            db.describe(&sql)
                .await
                .map_err(Failure::from_sqlx)?
                .columns(),
        )
    {
        return Err(refused(CHANGED));
    }
    if fields(db, &table).await? != metadata {
        return Err(refused(CHANGED));
    }
    tokio::select! {
        biased;
        result = writer.finish() => result.map_err(refused)?,
        _ = wait_for_cancel(&token) => return Err(cancelled()),
    }
    Ok(Reply::Exported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_export_values_never_use_preview_clipping_or_lossy_decoding() {
        let text = "é\0😀\n".repeat(20_000);
        assert_eq!(
            value(text.as_bytes(), CellKind::Text, text.len()).unwrap(),
            text
        );
        assert_eq!(value(b"", CellKind::Text, 0).unwrap(), "");
        assert!(value(&[0xff], CellKind::Text, 10).is_err());
        assert_eq!(value(b"ab", CellKind::Bytes, 6).unwrap(), "0x6162");
        assert_eq!(
            value(&[0; 1000], CellKind::Bytes, 2002).unwrap(),
            format!("0x{}", "00".repeat(1000))
        );
        assert!(value(&[0; 1000], CellKind::Bytes, 2001).is_err());
        assert_eq!(
            value(&[0xff; 8], CellKind::Bit, 20).unwrap(),
            u64::MAX.to_string()
        );
    }
}
