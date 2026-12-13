//! A single read of the full table on the owning worker. The display
//! collector deliberately clips cells, so export decodes raw values instead.
use super::*;
use crate::backend::table_stream::Sink;

const LARGE: &str = "A table export row exceeds 16 MiB";
const INVALID: &str = "Could not decode an exact SQLite value for export";

fn values(row: &SqliteRow, storage: &mut String) -> Result<Vec<Option<String>>, String> {
    let mut remaining = SQLITE_MAX_RESULT_BYTES
        .checked_sub(row.len() * std::mem::size_of::<Option<String>>())
        .ok_or(LARGE)?;
    let mut cells = Vec::with_capacity(row.len());
    for i in 0..row.len() {
        let raw = row.try_get_raw(i).map_err(database_error)?;
        if raw.is_null() {
            storage.push('N');
            cells.push(None);
            continue;
        }
        let kind = raw.type_info().into_owned();
        storage.push(match kind.name() {
            "INTEGER" => 'I',
            "REAL" => 'R',
            "BLOB" => 'B',
            "TEXT" => 'T',
            _ => return Err(INVALID.into()),
        });
        let value = match kind.name() {
            "INTEGER" => <i64 as Decode<Sqlite>>::decode(raw)
                .map_err(|_| INVALID)?
                .to_string(),
            "REAL" => format_real(<f64 as Decode<Sqlite>>::decode(raw).map_err(|_| INVALID)?),
            "BLOB" => {
                let bytes = <&[u8] as Decode<Sqlite>>::decode(raw).map_err(|_| INVALID)?;
                if bytes.len().saturating_mul(2).saturating_add(3) > remaining {
                    return Err(LARGE.into());
                }
                blob_literal(bytes)
            }
            "TEXT" => {
                let bytes = <&[u8] as Decode<Sqlite>>::decode(raw).map_err(|_| INVALID)?;
                if bytes.len() > remaining {
                    return Err(LARGE.into());
                }
                std::str::from_utf8(bytes)
                    .map_err(|_| {
                        "SQLite TEXT contains invalid UTF-8. Export the value as a BLOB instead"
                    })?
                    .to_owned()
            }
            _ => return Err(INVALID.into()),
        };
        remaining = remaining.checked_sub(value.len()).ok_or(LARGE)?;
        cells.push(Some(value));
    }
    Ok(cells)
}

async fn produce(
    db: &mut SqliteConnection,
    namespace: &str,
    table: &str,
    sink: Sink,
) -> Result<(), String> {
    if sink.cancelled() {
        return Err("Table export cancelled".into());
    }
    refresh_catalog(db, Some(namespace)).await?;
    let version = grid::version(db, namespace).await?;
    let (sql, columns) = ordering::select(db, namespace, table, None).await?;
    let mut writer = sink.start(columns)?;
    if writer.cancelled() {
        return Err("Table export cancelled".into());
    }
    {
        let mut stream = sqlx::query(&sql).persistent(false).fetch(&mut *db);
        let mut storage = String::new();
        while let Some(row) = stream.try_next().await.map_err(database_error)? {
            storage.clear();
            writer
                .push_with_storage(values(&row, &mut storage)?, &storage)
                .await?;
        }
    }
    if version != grid::version(db, namespace).await? {
        return Err(
            "The SQLite schema changed during export. Reload the table and try again".into(),
        );
    }
    writer.finish().await
}

pub(super) async fn run(
    db: &mut SqliteConnection,
    namespace: &str,
    table: &str,
    sink: Sink,
    shared: &Shared,
    cancel: &AtomicBool,
    reply: &oneshot::Sender<Result<(), SqliteSessionError>>,
) -> Result<(), String> {
    let token = sink.cancellation();
    let stop = async {
        while !token.is_cancelled() && shared.keep_running() && !reply.is_closed() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let result = tokio::select! {
        biased;
        _ = stop => Err("Table export cancelled".into()),
        result = produce(db, namespace, table, sink) => result,
    };
    if token.is_cancelled() || reply.is_closed() {
        cancel.store(true, Ordering::Release);
    }
    if result.is_err() {
        // A failed writer can leave SQLite computing the next row. Keep
        // the progress interrupt armed until its thread acknowledges idle.
        *lock(&shared.current) = Some(Arc::new(AtomicBool::new(true)));
        let _ = db.ping().await;
    }
    result
}
