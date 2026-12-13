//! Offline, bounded conversion and comparison of complete tabular files. Each side is
//! externally sorted by exact key, then merged directly into a private new
//! report. A malformed final record, duplicate key or cancellation publishes
//! nothing. No database connection or async runtime is needed.
mod archive;
mod script;
mod sort;
mod structured;
mod updates;
pub use script::{file_insert_script, ScriptTarget};
pub(in crate::backend) use updates::Baseline;

use super::compare::positions;
use crate::backend::result_files::{publish_temporary, Cancellation};
use crate::postgres::transfer::csv::{CsvCell, CsvOptions, Parser};
use flate2::read::MultiGzDecoder;
use serde::Serialize;
use sort::{Record, Run, Sorter};
use std::{
    cmp::Ordering,
    collections::HashSet,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufWriter, Read, Seek, Write},
    path::{Path, PathBuf},
};

const CHUNK: usize = 64 * 1024;
const MAX_ROWS: u64 = 50_000_000;
const MAX_FILE: u64 = 8 * 1024 * 1024 * 1024;
const LARGE: &str = "Each input file must fit 8 GiB before and after decompression";
const FILE: &str = "Choose a readable regular file, without symlinks";
const CHANGED: &str = "An input file changed while being read. Choose completed exports";
const HEADER: &str =
    "Each file needs a header with unique, nonempty column names up to 1,024 bytes";
const OUTPUT: &str =
    "Could not write the complete comparison report. Check permissions and free space";
const CANCELLED: &str = "File operation cancelled";

#[derive(Default, Debug, PartialEq, Eq)]
pub struct FileComparison {
    pub added: u64,
    pub missing: u64,
    pub changed: u64,
    pub unchanged: u64,
}

fn check(cancel: &Cancellation) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

// Resolve the containing directory once. Do not follow a link at either
// selected leaf, including a dangling symlink at the report destination.
fn selected_path(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .ok_or("Choose an absolute file path")?;
    let name = path.file_name().ok_or("Choose a file name")?;
    if !fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("Choose an existing directory without symlinks".into());
    }
    Ok(parent
        .canonicalize()
        .map_err(|_| "Cannot access the chosen directory")?
        .join(name))
}

fn extension(path: &Path) -> String {
    let ext = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ext.strip_suffix(".gz")
        .unwrap_or(&ext)
        .rsplit_once('.')
        .map_or("", |(_, suffix)| suffix)
        .to_owned()
}
pub(in crate::backend) fn structured_file(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "xml" | "json" | "jsonl" | "ndjson" | "parquet" | "zip"
    )
}

struct Source {
    path: PathBuf,
    file: File,
    original: Metadata,
}

impl Source {
    fn open(path: &Path) -> Result<Self, String> {
        let path = selected_path(path)?;
        let original = fs::symlink_metadata(&path).map_err(|_| FILE)?;
        if !original.is_file() {
            return Err(FILE.into());
        }
        if original.len() > MAX_FILE {
            return Err(LARGE.into());
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        let file = options.open(&path).map_err(|_| FILE)?;
        let source = Self {
            path,
            file,
            original,
        };
        source.verify()?;
        Ok(source)
    }

    fn verify(&self) -> Result<(), String> {
        for metadata in [self.file.metadata(), fs::symlink_metadata(&self.path)] {
            let metadata = metadata.map_err(|_| CHANGED)?;
            if !metadata.is_file()
                || metadata.len() != self.original.len()
                || metadata.modified().map_err(|_| CHANGED)?
                    != self.original.modified().map_err(|_| CHANGED)?
            {
                return Err(CHANGED.into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.dev() != self.original.dev()
                    || metadata.ino() != self.original.ino()
                    || metadata.ctime() != self.original.ctime()
                    || metadata.ctime_nsec() != self.original.ctime_nsec()
                {
                    return Err(CHANGED.into());
                }
            }
        }
        Ok(())
    }

    fn input<'a>(
        &'a self,
        options: &CsvOptions,
        cancel: &'a Cancellation,
    ) -> Result<Input<'a>, String> {
        let mut file = &self.file;
        let mut signature = [0; 2];
        if self.original.len() >= 2 {
            file.read_exact(&mut signature).map_err(|_| FILE)?;
            file.rewind().map_err(|_| FILE)?;
        }
        let reader = Checked {
            raw: file.take(self.original.len()),
            cancel,
        };
        let stream: Box<dyn Read + 'a> = if signature == [0x1f, 0x8b] {
            Box::new(MultiGzDecoder::new(reader))
        } else if self
            .path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gz"))
        {
            return Err("The selected gzip file has no gzip header".into());
        } else {
            Box::new(reader)
        };
        let ext = extension(&self.path);
        let canonical;
        let (stream, options) = if ext == "xlsx" {
            let file =
                crate::backend::csv_transfers::workbook_table(stream, &options.null_token, cancel)?;
            self.verify()?;
            canonical = CsvOptions {
                null_token: options.null_token.clone(),
                ..Default::default()
            };
            (Box::new(file) as Box<dyn Read>, &canonical)
        } else {
            (stream, options)
        };
        let records = if ext == "zip" {
            Records::Structured(Box::new(archive::Parts::open(
                &self.file,
                self.original.len(),
                cancel,
            )?))
        } else if structured_file(&self.path) {
            Records::Structured(structured::open(
                &ext,
                &self.file,
                stream,
                signature == [0x1f, 0x8b],
            )?)
        } else {
            Records::delimited(stream, options)?
        };
        Ok(Input {
            records,
            cancel,
            expanded: 0,
            number: 0,
            null: options.null_token.clone(),
        })
    }
}

struct Checked<'a> {
    raw: io::Take<&'a File>,
    cancel: &'a Cancellation,
}

impl Read for Checked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other(CANCELLED));
        }
        let read = self.raw.read(buf)?;
        if read == 0 && !buf.is_empty() && self.raw.limit() != 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(read)
    }
}

struct Input<'a> {
    records: Records<'a>,
    cancel: &'a Cancellation,
    expanded: u64,
    number: u64,
    null: String,
}

enum Records<'a> {
    Delimited(Box<Delimited<'a>>),
    Structured(Box<dyn structured::Rows + 'a>),
}

impl<'a> Records<'a> {
    fn delimited(stream: Box<dyn Read + 'a>, options: &CsvOptions) -> Result<Self, String> {
        Ok(Records::Delimited(Box::new(Delimited {
            stream,
            parser: Parser::new(options).map_err(|e| e.to_string())?,
            chunk: vec![0; CHUNK],
            offset: 0,
            end: 0,
            finished: false,
        })))
    }
}

struct Delimited<'a> {
    stream: Box<dyn Read + 'a>,
    parser: Parser,
    chunk: Vec<u8>,
    offset: usize,
    end: usize,
    finished: bool,
}

impl Delimited<'_> {
    fn record(
        &mut self,
        cancel: &Cancellation,
        expanded: &mut u64,
    ) -> Result<Option<Vec<CsvCell>>, String> {
        while !self.finished {
            if self.offset == self.end {
                check(cancel)?;
                self.end = self.stream.read(&mut self.chunk).map_err(|_| {
                    if cancel.is_cancelled() {
                        CANCELLED
                    } else {
                        "Could not read the complete input. Check for damaged or truncated gzip data"
                    }
                })?;
                self.offset = 0;
                if self.end == 0 {
                    self.finished = true;
                    return self.parser.finish().map_err(|e| e.to_string());
                }
                *expanded += self.end as u64;
                if *expanded > MAX_FILE {
                    return Err(LARGE.into());
                }
            }
            while self.offset < self.end {
                let byte = self.chunk[self.offset];
                self.offset += 1;
                if let Some(record) = self.parser.push(byte).map_err(|e| e.to_string())? {
                    return Ok(Some(record));
                }
            }
        }
        Ok(None)
    }
}

impl Input<'_> {
    fn record(&mut self) -> Result<Option<Vec<CsvCell>>, String> {
        check(self.cancel)?;
        self.number += 1;
        match &mut self.records {
            Records::Delimited(csv) => csv.record(self.cancel, &mut self.expanded),
            Records::Structured(rows) => {
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                let bytes = row.iter().flatten().map(String::len).sum::<usize>();
                if bytes > 16 * 1024 * 1024 {
                    return Err("A record exceeds 16 MiB".into());
                }
                self.expanded += bytes as u64;
                if self.expanded > MAX_FILE {
                    return Err(LARGE.into());
                }
                Ok(Some(
                    row.into_iter()
                        .map(|v| CsvCell {
                            quoted: v.is_some(),
                            value: v.unwrap_or_else(|| self.null.clone()),
                        })
                        .collect(),
                ))
            }
        }
    }

    fn header(&mut self) -> Result<Vec<String>, String> {
        let fields = self.record()?.ok_or(HEADER)?;
        let mut names = HashSet::new();
        if fields.is_empty()
            || fields.iter().any(|field| {
                field.value.trim().is_empty()
                    || field.value.len() > 1024
                    || field.value.chars().any(char::is_control)
                    || !names.insert(&field.value)
            })
        {
            return Err(HEADER.into());
        }
        Ok(fields.into_iter().map(|cell| cell.value).collect())
    }

    fn sorted(mut self, order: &[usize], keys: usize, options: &CsvOptions) -> Result<Run, String> {
        let mut sorter = Sorter::default();
        while let Some(row) = self.record()? {
            let record = Record::new(row, order, keys, options)
                .map_err(|message| format!("Record {}. {message}", self.number))?;
            sorter.push(record, self.cancel)?;
        }
        sorter.finish(self.cancel)
    }
}

/// Stream logical records through a bounded consumer. Always validate the
/// tail and gzip trailer, even when only a range will be staged.
pub(in crate::backend) fn visit_import(
    path: &Path,
    tab: bool,
    range: Option<std::ops::RangeInclusive<u64>>,
    cancel: &Cancellation,
    mut visit: impl FnMut(&[String], u64, Vec<Option<String>>) -> Result<(), String>,
) -> Result<u64, String> {
    check(cancel)?;
    let file = Source::open(path)?;
    let options = CsvOptions {
        delimiter: if tab { "\t" } else { "," }.into(),
        ..Default::default()
    };
    let mut input = file.input(&options, cancel)?;
    let columns = input.header()?;
    let mut total = 0;
    while let Some(record) = input.record()? {
        total += 1;
        if total > MAX_ROWS {
            return Err("Choose a file with at most 50 million data rows".into());
        }
        if record.len() != columns.len() {
            return Err(format!("Data row {total} does not match the header width"));
        }
        if range.as_ref().is_none_or(|r| r.contains(&total)) {
            let row = record
                .into_iter()
                .map(|c| (!c.is_null(&options)).then_some(c.value))
                .collect();
            visit(&columns, total, row)?;
        }
    }
    file.verify()?;
    if total == 0 || range.is_some_and(|r| *r.end() > total) {
        return Err(format!(
            "The file contains {total} data rows. Choose a range within the file"
        ));
    }
    check(cancel)?;
    Ok(total)
}

/// Validate the entire file, including late syntax errors and gzip trailers,
/// but retain only the requested inclusive, one-based data record range.
pub(in crate::backend) fn review_rows(
    path: &Path,
    tab: bool,
    range: Option<std::ops::RangeInclusive<u64>>,
    cancel: &Cancellation,
) -> Result<(super::Dataset, u64), String> {
    use crate::backend::delimited::{LIMIT, MAX_BYTES};
    use crate::backend::grid_changes::{IMPORT_CELLS, IMPORT_ROWS};
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut bytes = 0;
    let total = visit_import(path, tab, range, cancel, |names, _, record| {
        if columns.is_empty() {
            columns = names.to_vec();
            bytes = names.iter().map(|v| v.len() + 1).sum::<usize>();
        }
        bytes += record
            .iter()
            .map(|v| v.as_ref().map_or(2, String::len) + 1)
            .sum::<usize>();
        if bytes > MAX_BYTES
            || rows.len() >= IMPORT_ROWS
            || (rows.len() + 1) * columns.len() > IMPORT_CELLS
        {
            return Err(LIMIT.into());
        }
        rows.push(record);
        Ok(())
    })?;
    Ok((
        super::Dataset {
            columns,
            rows,
            ..Default::default()
        },
        total,
    ))
}

#[derive(Serialize)]
struct Difference<'a> {
    kind: &'static str,
    key: Vec<&'a str>,
    before: Option<Vec<Option<&'a str>>>,
    after: Option<Vec<Option<&'a str>>>,
    #[serde(rename = "beforeStorage", skip_serializing_if = "Option::is_none")]
    before_storage: Option<Vec<&'static str>>,
    #[serde(rename = "afterStorage", skip_serializing_if = "Option::is_none")]
    after_storage: Option<Vec<&'static str>>,
}

fn storage_names(tags: &str) -> Option<Vec<&'static str>> {
    (!tags.is_empty()).then(|| {
        tags.bytes()
            .map(|tag| match tag {
                b'I' => "integer",
                b'R' => "real",
                b'T' => "text",
                b'B' => "blob",
                _ => "null",
            })
            .collect()
    })
}

fn report(
    mut before: Run,
    mut after: Run,
    order: &[usize],
    columns: &[String],
    keys: &[String],
    output: &mut impl Write,
    cancel: &Cancellation,
) -> Result<FileComparison, String> {
    output.write_all(b"{\"columns\":").map_err(|_| OUTPUT)?;
    serde_json::to_writer(&mut *output, columns).map_err(|_| OUTPUT)?;
    output.write_all(b",\"keys\":").map_err(|_| OUTPUT)?;
    serde_json::to_writer(&mut *output, keys).map_err(|_| OUTPUT)?;
    output
        .write_all(b",\"differences\":[")
        .map_err(|_| OUTPUT)?;
    let mut counts = FileComparison::default();
    let mut first = true;
    let mut old = before.next()?;
    let mut new = after.next()?;
    while let Some(ordering) = sort::compare(old.as_ref(), new.as_ref()) {
        check(cancel)?;
        let (left, right) = match ordering {
            Ordering::Equal => (old.take(), new.take()),
            Ordering::Less => (old.take(), None),
            Ordering::Greater => (None, new.take()),
        };
        let kind = match (&left, &right) {
            (Some(a), Some(b)) if a.same(b) => {
                counts.unchanged += 1;
                None
            }
            (Some(_), Some(_)) => {
                counts.changed += 1;
                Some("changed")
            }
            (Some(_), None) => {
                counts.missing += 1;
                Some("missing")
            }
            (None, Some(_)) => {
                counts.added += 1;
                Some("added")
            }
            (None, None) => unreachable!(),
        };
        if let Some(kind) = kind {
            let (before, before_storage) = left
                .as_ref()
                .map(|r| r.decode(order))
                .transpose()?
                .map(|(cells, tags)| (Some(cells), storage_names(&tags)))
                .unwrap_or_default();
            let (after, after_storage) = right
                .as_ref()
                .map(|r| r.decode(order))
                .transpose()?
                .map(|(cells, tags)| (Some(cells), storage_names(&tags)))
                .unwrap_or_default();
            let row = before.as_ref().or(after.as_ref()).ok_or(OUTPUT)?;
            let key = order[..keys.len()]
                .iter()
                .map(|&index| row[index].ok_or(OUTPUT))
                .collect::<Result<Vec<_>, _>>()?;
            if !first {
                output.write_all(b",").map_err(|_| OUTPUT)?;
            }
            first = false;
            serde_json::to_writer(
                &mut *output,
                &Difference {
                    kind,
                    key,
                    before,
                    after,
                    before_storage,
                    after_storage,
                },
            )
            .map_err(|_| OUTPUT)?;
        }
        // Release the current pair before reading another pair of large rows.
        drop((left, right));
        if ordering != Ordering::Greater {
            old = before.next()?;
        }
        if ordering != Ordering::Less {
            new = after.next()?;
        }
    }
    write!(
        output,
        "],\"added\":{},\"missing\":{},\"changed\":{},\"unchanged\":{}}}",
        counts.added, counts.missing, counts.changed, counts.unchanged
    )
    .map_err(|_| OUTPUT)?;
    Ok(counts)
}

/// Compare two complete CSV or TSV exports on a blocking file worker. Both
/// compressed and plain inputs are streamed. Differences are in deterministic
/// encoded-key order, with cells in the first file's original column order.
/// The destination is published once, after successful parsing and merging.
pub fn compare_files(
    before: &Path,
    after: &Path,
    keys: &[String],
    tab: bool,
    destination: &Path,
    cancel: &Cancellation,
) -> Result<FileComparison, String> {
    check(cancel)?;
    let destination = selected_path(destination)?;
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err("Choose a new file for the comparison report".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(OUTPUT.into()),
    }
    let options = CsvOptions {
        delimiter: if tab { "\t" } else { "," }.into(),
        ..Default::default()
    };
    let left = Source::open(before)?;
    let right = Source::open(after)?;
    let mut a = left.input(&options, cancel)?;
    let mut b = right.input(&options, cancel)?;
    let columns = a.header()?;
    let other = b.header()?;
    let (order, after_order) = orders(&columns, &other, keys)?;
    let before = a
        .sorted(&order, keys.len(), &options)
        .map_err(|e| format!("First file. {e}"))?;
    let after = b
        .sorted(&after_order, keys.len(), &options)
        .map_err(|e| format!("Second file. {e}"))?;
    publish_comparison(
        before,
        after,
        &order,
        &columns,
        keys,
        &destination,
        cancel,
        || {
            left.verify()?;
            right.verify()
        },
    )
}

fn orders(
    columns: &[String],
    other: &[String],
    keys: &[String],
) -> Result<(Vec<usize>, Vec<usize>), String> {
    if columns.len() != other.len() {
        return Err("Both inputs must have the same named columns".into());
    }
    if keys.is_empty()
        || keys.len() > columns.len()
        || keys.iter().any(|s| s.len() > 1024)
        || keys.iter().collect::<HashSet<_>>().len() != keys.len()
    {
        return Err("Choose one or more distinct comparison key columns".into());
    }
    let mut order = positions(columns, keys)?;
    let key_indices = order.iter().copied().collect::<HashSet<_>>();
    order.extend((0..columns.len()).filter(|i| !key_indices.contains(i)));
    let remap = positions(other, columns)?;
    let after_order = order.iter().map(|&i| remap[i]).collect::<Vec<_>>();
    Ok((order, after_order))
}

use crate::backend::grid_changes::TablePin;

/// Compare two complete reads, including rows outside either displayed page.
pub fn compare_tables(
    before: &TablePin,
    after: &TablePin,
    keys: &[String],
    destination: &Path,
    cancel: &Cancellation,
) -> Result<FileComparison, String> {
    check(cancel)?;
    let destination = selected_path(destination)?;
    if destination.try_exists().map_err(|_| OUTPUT)? {
        return Err("Choose a new comparison report file".into());
    }
    let columns = before.columns();
    let (order, first, second) = sorted_tables(before, after, keys, cancel)?;
    publish_comparison(
        first,
        second,
        &order,
        columns,
        keys,
        &destination,
        cancel,
        || Ok(()),
    )
}

fn sorted_tables(
    before: &TablePin,
    after: &TablePin,
    keys: &[String],
    cancel: &Cancellation,
) -> Result<(Vec<usize>, Run, Run), String> {
    let columns = before.columns();
    let (order, after_order) = orders(columns, after.columns(), keys)?;
    let sort = |table: &TablePin, indices: &[usize]| {
        let options = CsvOptions::default();
        let mut sorter = Sorter::default();
        table.visit_with_storage(None, cancel, |_, n, row, storage| {
            let cells = row
                .into_iter()
                .map(|value| CsvCell {
                    quoted: value.is_some(),
                    value: value.unwrap_or_else(|| options.null_token.clone()),
                })
                .collect();
            // Cross-engine comparisons retain the portable text contract.
            let tags = if before.typed && after.typed {
                storage
            } else {
                ""
            };
            let record = Record::classified(cells, indices, keys.len(), &options, tags)
                .map_err(|e| format!("Row {n}. {e}"))?;
            sorter.push(record, cancel)
        })?;
        sorter.finish(cancel)
    };
    let first = sort(before, &order).map_err(|e| format!("Pinned table. {e}"))?;
    let second = sort(after, &after_order).map_err(|e| format!("Current table. {e}"))?;
    Ok((order, first, second))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableSubset {
    SourceOnly,
    ChangedSource,
    NewOrChanged,
    CurrentOnly,
    ChangedCurrent,
    Unchanged,
}

/// Select a subset of a complete key comparison. Both sides are read to
/// the end so a late duplicate, cancellation or damaged spool fails the pin.
pub fn select_rows(
    runtime: &tokio::runtime::Handle,
    source: &TablePin,
    destination: &TablePin,
    keys: &[String],
    selection: TableSubset,
    cancel: &Cancellation,
) -> Result<TablePin, String> {
    use TableSubset::*;
    check(cancel)?;
    let (order, mut left, mut right) = sorted_tables(source, destination, keys, cancel)?;
    // Both sorted records are arranged in key-first source order. Restore
    // the originating table's column order when selecting current values.
    let current = matches!(selection, CurrentOnly | ChangedCurrent);
    let (columns, order) = if current {
        let (_, remap) = orders(source.columns(), destination.columns(), keys)?;
        (destination.columns(), remap)
    } else {
        (source.columns(), order)
    };
    let mut baseline = matches!(selection, ChangedSource | ChangedCurrent)
        .then(updates::Recording::new)
        .transpose()?;
    let mut pin = TablePin::capture(runtime, cancel, |sink| async {
        let mut writer = sink.start(columns.to_owned())?;
        let mut a = left.next()?;
        let mut b = right.next()?;
        while let Some(ordering) = sort::compare(a.as_ref(), b.as_ref()) {
            check(cancel)?;
            let selected = match ordering {
                Ordering::Less => matches!(selection, SourceOnly | NewOrChanged),
                Ordering::Greater => selection == CurrentOnly,
                Ordering::Equal => {
                    let same = a.as_ref().ok_or(OUTPUT)?.same(b.as_ref().ok_or(OUTPUT)?);
                    match selection {
                        ChangedSource | ChangedCurrent | NewOrChanged => !same,
                        Unchanged => same,
                        SourceOnly | CurrentOnly => false,
                    }
                }
            };
            if selected {
                if let Some(baseline) = &mut baseline {
                    let opposite = if current { &a } else { &b }.as_ref().ok_or(OUTPUT)?;
                    baseline.push(opposite, &order)?;
                }
                let record = if current { &b } else { &a }.as_ref().ok_or(OUTPUT)?;
                let (values, storage) = record.decode(&order)?;
                let cells = values
                    .into_iter()
                    .map(|cell| cell.map(str::to_owned))
                    .collect();
                writer.push_with_storage(cells, &storage).await?;
            }
            if ordering != Ordering::Greater {
                a = left.next()?;
            }
            if ordering != Ordering::Less {
                b = right.next()?;
            }
        }
        writer.finish().await
    })?;
    pin.baseline = baseline
        .map(|recording| recording.finish(keys))
        .transpose()?;
    Ok(pin)
}

#[allow(clippy::too_many_arguments)]
fn publish_comparison(
    before: Run,
    after: Run,
    order: &[usize],
    columns: &[String],
    keys: &[String],
    destination: &Path,
    cancel: &Cancellation,
    verify: impl FnOnce() -> Result<(), String>,
) -> Result<FileComparison, String> {
    check(cancel)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".dbunk-comparison-")
        .tempfile_in(destination.parent().ok_or(OUTPUT)?)
        .map_err(|_| OUTPUT)?;
    let mut writer = BufWriter::with_capacity(CHUNK, &mut temporary);
    let counts = report(before, after, order, columns, keys, &mut writer, cancel)?;
    writer.flush().map_err(|_| OUTPUT)?;
    drop(writer);
    temporary.as_file().sync_all().map_err(|_| OUTPUT)?;
    verify()?;
    publish_temporary(temporary, destination, cancel).map_err(|e| e.to_string())?;
    Ok(counts)
}

#[cfg(test)]
mod tests;
