//! A split export is a single, atomically published ZIP. Each member has
//! its own schema/footer. The last entry binds the set to the complete read.
use super::*;
use std::io::Seek;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub(crate) const MAX_PARTS: u64 = 10_000;
pub(crate) const INDEX: &str = "table.json";
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub version: u8,
    pub format: Format,
    pub columns: Vec<String>,
    pub rows: u64,
    pub rows_per_file: u64,
}
impl Format {
    pub fn compressed(self) -> bool {
        matches!(self, Self::Xlsx | Self::Parquet)
    }
    pub fn compression_label(self, compression: ExportCompression) -> &'static str {
        if matches!(self, Self::Xlsx) && compression == ExportCompression::None {
            "Deflate"
        } else {
            compression.label(matches!(self, Self::Parquet))
        }
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::JsonLines => "jsonl",
            Self::Json => "json",
            Self::Xlsx => "xlsx",
            Self::Xml => "xml",
            Self::Parquet => "parquet",
        }
    }
    pub(crate) fn part(self, number: u64) -> String {
        format!("part-{number:05}.{}", self.extension())
    }
}

pub(super) async fn write(
    output: impl Write + Seek + Send,
    mut input: Receiver,
    format: Format,
    limit: u64,
    cancel: &Cancellation,
) -> Result<Option<u64>, String> {
    let Some(batch) = input.recv().await else {
        return Ok(None);
    };
    let columns = batch.columns;
    let mut batch = batch.rows.into_iter().peekable();
    let mut archive = ZipWriter::new(output);
    let method = if format.compressed() {
        CompressionMethod::Stored
    } else {
        CompressionMethod::Deflated
    };
    let options = SimpleFileOptions::default()
        .large_file(true)
        .compression_method(method);
    let mut rows = 0;
    let mut part = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        part += 1;
        if part > MAX_PARTS {
            return Err("Select a larger part size to stay within 10,000 files".into());
        }
        archive
            .start_file(format.part(part), options)
            .map_err(|e| e.to_string())?;
        let mut encoder =
            Encoder::new(&mut archive, format, &columns).map_err(|e| e.to_string())?;
        let mut n = 0;
        // Look ahead across batch boundaries. Exact multiples of the part
        // size must not produce an extra empty member.
        let more = loop {
            if batch.peek().is_none() {
                let Some(next) = input.recv().await else {
                    break false;
                };
                if next.columns != columns {
                    return Err(BAD_WIDTH.into());
                }
                batch = next.rows.into_iter().peekable();
                continue;
            }
            if n == limit {
                break true;
            }
            let row = batch.next().unwrap();
            encoder.push(&row, cancel).map_err(|e| e.to_string())?;
            n += 1;
        };
        encoder.finish(cancel).map_err(|e| e.to_string())?;
        rows += n;
        if !more {
            break;
        }
    }
    archive
        .start_file(
            INDEX,
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
        )
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(
        &mut archive,
        &Manifest {
            version: 1,
            format,
            columns,
            rows,
            rows_per_file: limit,
        },
    )
    .map_err(|e| e.to_string())?;
    archive.finish().map_err(|e| e.to_string())?;
    Ok(Some(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::export_configurations::ExportCompression;
    #[test]
    fn empty_tables_keep_metadata_and_late_failures_publish_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        for abort in [false, true] {
            let path = dir
                .path()
                .join(if abort { "cancel.zip" } else { "empty.zip" });
            let token = Cancellation::default();
            let result = export_with_compression(
                rt.handle(),
                &path,
                Format::JsonLines,
                ExportCompression::Zip10k,
                &token,
                |sink| async {
                    let mut writer = sink.start(vec!["id".into()])?;
                    if abort {
                        for i in 0..11000 {
                            writer.push(vec![Some(i.to_string())]).await?;
                        }
                        token.cancel();
                    }
                    writer.finish().await
                },
            );
            if abort {
                assert!(result.is_err());
                assert!(!path.exists());
            } else {
                assert_eq!(result.unwrap().rows, 0);
                let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
                let index: Manifest =
                    serde_json::from_reader(archive.by_name(INDEX).unwrap()).unwrap();
                assert_eq!(index.columns, ["id"]);
                assert_eq!(index.rows, 0);
            }
        }
    }
}
