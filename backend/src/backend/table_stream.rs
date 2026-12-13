//! Complete relation exports. A producer losing its channel is not proof
//! that the query finished. Only a successful driver result AND a drained
//! file writer can publish the temporary file.
mod encoder;
pub(crate) mod parts;
use super::export_configurations::ExportCompression;
use super::result_files::{self, Cancellation};
use encoder::Encoder;
use std::{
    collections::HashSet,
    future::Future,
    io::{BufWriter, Write},
    path::Path,
    time::Duration,
};
use tokio::sync::mpsc;

const MIB: usize = 1024 * 1024;
const CANCELLED: &str = "Table export cancelled";
const BAD_WIDTH: &str = "The table columns changed during export";
const TOO_WIDE: &str = "A table export row exceeds 16 MiB";
type Row = Vec<Option<String>>;

pub struct Batch {
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
    // Optional row-major SQLite storage classes. Never mixed into cell text.
    pub(crate) storage: String,
}

pub struct Sink {
    output: mpsc::Sender<Batch>,
    cancel: Cancellation,
}

pub type Receiver = mpsc::Receiver<Batch>;

pub fn channel(cancel: Cancellation) -> (Sink, Receiver) {
    let (output, input) = mpsc::channel(2);
    (Sink { output, cancel }, input)
}

pub(crate) fn validate(columns: &[String]) -> Result<(), String> {
    let mut names = HashSet::new();
    if columns.is_empty()
        || columns.len() > 4096
        || columns
            .iter()
            .any(|c| c.is_empty() || c.len() > 4096 || !names.insert(c))
        || columns.iter().map(String::len).sum::<usize>() > MIB
    {
        return Err("Expected unique column names within the table export limits".into());
    }
    Ok(())
}

impl Sink {
    pub fn cancellation(&self) -> Cancellation {
        self.cancel.clone()
    }
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled() || self.output.is_closed()
    }
    pub fn start(self, columns: Vec<String>) -> Result<RowWriter, String> {
        validate(&columns)?;
        Ok(RowWriter {
            sink: self,
            columns,
            rows: Vec::new(),
            storage: String::new(),
            bytes: 0,
            sent: false,
        })
    }
    async fn send(
        &self,
        columns: &[String],
        rows: Vec<Row>,
        storage: String,
    ) -> Result<(), String> {
        if self.cancelled() {
            return Err(CANCELLED.into());
        }
        self.output
            .send(Batch {
                columns: columns.to_owned(),
                rows,
                storage,
            })
            .await
            .map_err(|_| CANCELLED.into())
    }
}

pub struct RowWriter {
    sink: Sink,
    columns: Vec<String>,
    rows: Vec<Row>,
    storage: String,
    bytes: usize,
    sent: bool,
}

impl RowWriter {
    pub fn cancelled(&self) -> bool {
        self.sink.cancelled()
    }
    pub async fn push(&mut self, row: Row) -> Result<(), String> {
        self.push_with_storage(row, "").await
    }

    pub(crate) async fn push_with_storage(
        &mut self,
        row: Row,
        storage: &str,
    ) -> Result<(), String> {
        if !storage.is_empty()
            && (storage.len() != row.len()
                || !storage.bytes().zip(&row).all(|(tag, cell)| match tag {
                    b'N' => cell.is_none(),
                    b'I' | b'R' | b'B' | b'T' => cell.is_some(),
                    _ => false,
                }))
        {
            return Err(BAD_WIDTH.into());
        }
        if self.cancelled() {
            return Err(CANCELLED.into());
        }
        if row.len() != self.columns.len() {
            return Err(BAD_WIDTH.into());
        }
        let bytes = row
            .iter()
            .flatten()
            .fold(std::mem::size_of_val(row.as_slice()), |n, v| {
                n.saturating_add(v.len())
            });
        if bytes > 16 * MIB {
            return Err(TOO_WIDE.into());
        }
        if !self.rows.is_empty() && self.bytes + bytes > 2 * MIB {
            self.flush().await?;
        }
        if !self.rows.is_empty() && self.storage.is_empty() != storage.is_empty() {
            return Err(BAD_WIDTH.into());
        }
        self.rows.push(row);
        self.storage.push_str(storage);
        self.bytes += bytes + storage.len();
        if self.rows.len() >= 128 || self.bytes >= 2 * MIB {
            self.flush().await?;
        }
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), String> {
        self.sink
            .send(
                &self.columns,
                std::mem::take(&mut self.rows),
                std::mem::take(&mut self.storage),
            )
            .await?;
        self.bytes = 0;
        self.sent = true;
        Ok(())
    }
    pub async fn finish(mut self) -> Result<(), String> {
        if !self.sent || !self.rows.is_empty() {
            self.flush().await?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Csv,
    Tsv,
    JsonLines,
    Json,
    Xlsx,
    Xml,
    Parquet,
}

pub struct Published {
    pub rows: u64,
    pub bytes: u64,
}

fn quoted(output: &mut dyn Write, value: &str) -> std::io::Result<()> {
    output.write_all(b"\"")?;
    for part in value.split_inclusive('"') {
        output.write_all(part.as_bytes())?;
        if part.ends_with('"') {
            output.write_all(b"\"")?;
        }
    }
    output.write_all(b"\"")
}

fn delimited<'a>(
    output: &mut dyn Write,
    tab: bool,
    fields: impl Iterator<Item = Option<&'a str>>,
) -> std::io::Result<()> {
    for (i, value) in fields.enumerate() {
        if i != 0 {
            output.write_all(if tab { b"\t" } else { b"," })?
        }
        match value {
            None => output.write_all(b"\\N")?,
            Some(value) => quoted(output, value)?,
        }
    }
    output.write_all(b"\n")
}

fn write_row(
    output: &mut dyn Write,
    format: Format,
    columns: &[String],
    row: &Row,
) -> std::io::Result<()> {
    if matches!(format, Format::JsonLines | Format::Json) {
        use serde::ser::{SerializeMap, Serializer};
        let mut ser = serde_json::Serializer::new(&mut *output);
        let mut map = ser.serialize_map(Some(columns.len()))?;
        for (key, value) in columns.iter().zip(row) {
            map.serialize_entry(key, value)?;
        }
        map.end()?;
        output.write_all(b"\n")
    } else {
        delimited(
            output,
            matches!(format, Format::Tsv),
            row.iter().map(Option::as_deref),
        )
    }
}

async fn drain(
    output: &mut (dyn Write + Send),
    mut input: Receiver,
    format: Format,
    cancel: &Cancellation,
) -> Result<Option<u64>, String> {
    // The driver may drop its sink just before returning an error.
    let Some(first) = input.recv().await else {
        return Ok(None);
    };
    let columns = first.columns;
    let mut writer = Encoder::new(output, format, &columns).map_err(|e| e.to_string())?;
    let mut count = 0;
    let mut rows = first.rows;
    loop {
        for row in &rows {
            writer.push(row, cancel).map_err(|e| e.to_string())?;
            count += 1;
        }
        let Some(next) = input.recv().await else {
            break;
        };
        if next.columns != columns {
            return Err(BAD_WIDTH.into());
        }
        rows = next.rows;
    }
    writer.finish(cancel).map_err(|e| e.to_string())?;
    Ok(Some(count))
}

pub(super) fn encode(
    out: &mut (dyn Write + Send),
    format: Format,
    columns: &[String],
    rows: &[Row],
    cancel: &Cancellation,
) -> std::io::Result<()> {
    let mut encoder = Encoder::new(out, format, columns)?;
    for row in rows {
        encoder.push(row, cancel)?;
    }
    encoder.finish(cancel)
}

/// Call from a blocking file worker. Keep disk backpressure off runtime
/// workers while still allowing the driver to run on the owning runtime.
pub fn export<F: Future<Output = Result<(), String>>>(
    runtime: &tokio::runtime::Handle,
    path: &Path,
    format: Format,
    gzip: bool,
    cancel: &Cancellation,
    produce: impl FnOnce(Sink) -> F,
) -> Result<Published, String> {
    let compression = if gzip {
        ExportCompression::Gzip
    } else {
        ExportCompression::None
    };
    export_with_compression(runtime, path, format, compression, cancel, produce)
}

pub fn export_with_compression<F: Future<Output = Result<(), String>>>(
    runtime: &tokio::runtime::Handle,
    path: &Path,
    format: Format,
    compression: ExportCompression,
    cancel: &Cancellation,
    produce: impl FnOnce(Sink) -> F,
) -> Result<Published, String> {
    let gzip = compression == ExportCompression::Gzip;
    if cancel.is_cancelled() {
        return Err(CANCELLED.into());
    }
    if gzip && format.compressed() {
        return Err("Choose a split ZIP or use the built-in file compression".into());
    }
    let parent = path
        .parent()
        .filter(|_| path.is_absolute() && path.file_name().is_some())
        .ok_or("Choose an absolute export path")?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Ok(_) => return Err("Choose a new file for the table export".into()),
        Err(e) => return Err(e.to_string()),
    }
    let mut file = tempfile::Builder::new()
        .prefix(".dbunk-export-")
        .tempfile_in(parent)
        .map_err(|e| e.to_string())?;
    let mut buffer = BufWriter::with_capacity(128 * 1024, &mut file);
    let (sink, input) = channel(cancel.clone());
    let count = runtime.block_on(async {
        let write = async {
            if let Some(rows) = compression.part_rows() {
                parts::write(&mut buffer, input, format, rows, cancel).await
            } else if gzip {
                let mut encoder =
                    flate2::write::GzEncoder::new(&mut buffer, flate2::Compression::fast());
                let count = drain(&mut encoder, input, format, cancel).await?;
                encoder.finish().map_err(|e| e.to_string())?;
                Ok(count)
            } else {
                drain(&mut buffer, input, format, cancel).await
            }
        };
        let work = async {
            let ((), count) = tokio::try_join!(produce(sink), write)?;
            count.ok_or_else(|| "No table metadata was received".to_owned())
        };
        let cancelled = async {
            while !cancel.is_cancelled() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::select! {result=work=>result,_=cancelled=>Err(CANCELLED.into())}
    })?;
    buffer.flush().map_err(|e| e.to_string())?;
    drop(buffer);
    file.as_file().sync_all().map_err(|e| e.to_string())?;
    let bytes = file.as_file().metadata().map_err(|e| e.to_string())?.len();
    result_files::publish_temporary(file, path, cancel).map_err(|e| e.to_string())?;
    Ok(Published { bytes, rows: count })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    #[test]
    fn more_than_the_grid_limit_streams_through_gzip_with_exact_nulls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rows.jsonl.gz");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let file = export(
            rt.handle(),
            &path,
            Format::JsonLines,
            true,
            &Cancellation::default(),
            |sink| async move {
                let mut writer = sink.start(vec![
                    "id".into(),
                    "note".into(),
                    "empty".into(),
                    "actual_null".into(),
                ])?;
                for n in 0..12_000 {
                    writer
                        .push(vec![
                            Some(n.to_string()),
                            Some("雪\n".repeat(300)),
                            Some(String::new()),
                            None,
                        ])
                        .await?;
                }
                writer.finish().await
            },
        )
        .unwrap();
        assert_eq!(file.rows, 12_000);
        let lines = BufReader::new(flate2::read::GzDecoder::new(
            std::fs::File::open(path).unwrap(),
        ))
        .lines();
        let mut seen = 0;
        for line in lines {
            let row: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(row["id"], seen.to_string());
            assert_eq!(row["note"], "雪\n".repeat(300));
            assert_eq!(row["empty"], "");
            assert!(row["actual_null"].is_null());
            seen += 1;
        }
        assert_eq!(seen, file.rows);
    }
    #[test]
    fn a_closed_channel_preserves_the_driver_error_before_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("error.csv");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = export(
            runtime.handle(),
            &path,
            Format::Csv,
            false,
            &Cancellation::default(),
            |sink| async move {
                drop(sink);
                tokio::task::yield_now().await;
                Err("permission denied".into())
            },
        );
        assert_eq!(result.err().as_deref(), Some("permission denied"));
        assert!(!path.exists());
    }
    #[test]
    fn late_driver_failure_and_cancellation_cannot_publish_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.csv");
        let rt = tokio::runtime::Runtime::new().unwrap();
        for fail in [true, false] {
            let cancel = Cancellation::default();
            let result = export(
                rt.handle(),
                &path,
                Format::Csv,
                false,
                &cancel,
                |sink| async {
                    let mut writer = sink.start(vec!["id".into()])?;
                    for n in 0..500 {
                        writer.push(vec![Some(n.to_string())]).await?;
                    }
                    writer.finish().await?;
                    if fail {
                        return Err("failed at EOF".into());
                    }
                    cancel.cancel();
                    Ok(())
                },
            );
            assert!(result.is_err());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
    #[test]
    fn csv_can_round_trip_a_literal_null_token_and_does_not_replace_a_racing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("records.csv");
        let rt = tokio::runtime::Runtime::new().unwrap();
        for race in [true, false] {
            let result = export(
                rt.handle(),
                &path,
                Format::Csv,
                false,
                &Cancellation::default(),
                |sink| async {
                    if race {
                        std::fs::write(&path, "occupied").unwrap();
                    }
                    let mut writer = sink.start(vec!["a".into(), "b".into(), "c".into()])?;
                    writer
                        .push(vec![Some(r"\N".into()), None, Some("a,\"b\"\nx".into())])
                        .await?;
                    writer.finish().await
                },
            );
            if race {
                assert!(result.is_err());
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "occupied");
                std::fs::remove_file(&path).unwrap();
            } else {
                assert!(result.is_ok());
                let data = crate::backend::delimited::parse(&std::fs::read(&path).unwrap(), false)
                    .unwrap();
                assert_eq!(
                    data.rows[0],
                    [Some(r"\N".into()), None, Some("a,\"b\"\nx".into())]
                );
            }
        }
    }
}
