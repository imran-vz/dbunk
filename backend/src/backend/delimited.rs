//! Small, fully reviewed imports. Reuse the streaming parser's quoted NULL
//! semantics and bound input before creating the editable snapshot.
use super::{
    dataset::{self, Dataset},
    grid_changes::{IMPORT_CELLS, IMPORT_ROWS},
    result_files::Cancellation,
};
use crate::postgres::transfer::csv::{CsvCell, CsvOptions, Parser};
use std::{collections::HashSet, path::Path};

pub const MAX_BYTES: usize = 1024 * 1024;
pub(super) const LIMIT: &str = "Select at most 1 MiB, 10,000 rows and 100,000 cells for review";

pub struct ReviewedInput {
    pub text: String,
    pub first: u64,
    pub last: u64,
    pub total: u64,
}

pub(super) fn record_range(
    selection: &str,
    max: u64,
) -> Result<Option<std::ops::RangeInclusive<u64>>, String> {
    let selection = selection.trim();
    let range = if selection.is_empty() {
        None
    } else {
        let (start, end) = selection.split_once('-').unwrap_or((selection, selection));
        let parse = |part: &str| {
            part.trim()
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0 && n <= 50_000_000)
                .ok_or("Use data rows such as 1-500, excluding the header")
        };
        let first = parse(start)?;
        let last = parse(end)?;
        if first > last || last - first >= max {
            return Err(format!("Choose 1 to {max} consecutive data rows"));
        }
        Some(first..=last)
    };
    Ok(range)
}

/// The row selector counts CSV records, not physical lines. Empty means
/// all records, so the default never silently imports just the first batch.
pub fn read_range(
    path: &Path,
    tab: bool,
    selection: &str,
    cancel: &Cancellation,
) -> Result<ReviewedInput, String> {
    let range = record_range(selection, IMPORT_ROWS as u64)?;
    let first = range.as_ref().map_or(1, |r| *r.start());
    let (data, total) = dataset::review_rows(path, tab, range, cancel)?;
    let last = first + data.rows.len() as u64 - 1;
    let text = editable(&data, tab)?;
    Ok(ReviewedInput {
        text,
        first,
        last,
        total,
    })
}

pub fn read_text(path: &Path, tab: bool) -> Result<String, String> {
    read_range(path, tab, "", &Cancellation::default()).map(|batch| batch.text)
}

fn validate_editor_text(data: &Dataset) -> Result<(), String> {
    if data
        .rows
        .iter()
        .flatten()
        .flatten()
        .any(|v| v.contains(['\r', '\0']))
    {
        return Err(
            "A cell contains a carriage return or NUL that cannot be preserved in the editor"
                .into(),
        );
    }
    Ok(())
}

/// Stage the pin through the same editable, quoted input as a file. The
/// destination driver still checks every type, key and value before review.
pub fn editable(data: &Dataset, tab: bool) -> Result<String, String> {
    if data.truncated
        || data.columns.is_empty()
        || data.rows.is_empty()
        || data.rows.len() > IMPORT_ROWS
        || data.columns.len().saturating_mul(data.rows.len()) > IMPORT_CELLS
    {
        return Err(LIMIT.into());
    }
    validate_editor_text(data)?;
    let options = CsvOptions {
        delimiter: if tab { "\t" } else { "," }.into(),
        ..Default::default()
    };
    let mut output = Vec::new();
    let headers: Vec<_> = data.columns.iter().cloned().map(Some).collect();
    for row in std::iter::once(&headers).chain(&data.rows) {
        if row.len() != headers.len() {
            return Err("Rows must match all named columns".into());
        }
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                output.push(options.delimiter.as_bytes()[0]);
            }
            for chunk in crate::postgres::transfer::csv::encode_cell(cell.as_deref(), &options)
                .map_err(|e| e.to_string())?
            {
                if output.len() + chunk.len() >= MAX_BYTES {
                    return Err(LIMIT.into());
                }
                output.extend(chunk);
            }
        }
        output.push(b'\n');
    }
    String::from_utf8(output).map_err(|_| "Use UTF-8 text".into())
}

pub fn parse(input: &[u8], tab: bool) -> Result<Dataset, String> {
    if input.len() > MAX_BYTES {
        return Err(LIMIT.into());
    }
    let options = CsvOptions {
        delimiter: if tab { "\t" } else { "," }.into(),
        ..Default::default()
    };
    let mut parser = Parser::new(&options).map_err(|e| e.to_string())?;
    let mut result = Dataset::default();
    let mut push = |cells: Vec<CsvCell>| -> Result<(), String> {
        if result.columns.is_empty() {
            let mut unique = HashSet::new();
            if cells.is_empty()
                || cells.iter().any(|cell| {
                    cell.value.trim().is_empty()
                        || cell.value.len() > 1024
                        || cell.value.chars().any(char::is_control)
                        || !unique.insert(&cell.value)
                })
            {
                return Err("Use one header row with unique column names".into());
            }
            result.columns = cells.into_iter().map(|cell| cell.value).collect();
        } else {
            if cells.len() != result.columns.len() {
                return Err(format!(
                    "Record {} does not match the header width",
                    result.rows.len() + 2
                ));
            }
            if result.rows.len() >= IMPORT_ROWS
                || (result.rows.len() + 1) * cells.len() > IMPORT_CELLS
            {
                return Err(LIMIT.into());
            }
            result.rows.push(
                cells
                    .into_iter()
                    .map(|cell| (!cell.is_null(&options)).then_some(cell.value))
                    .collect(),
            );
        }
        Ok(())
    };
    for &byte in input {
        if let Some(cells) = parser.push(byte).map_err(|e| e.to_string())? {
            push(cells)?
        }
    }
    if let Some(cells) = parser.finish().map_err(|e| e.to_string())? {
        push(cells)?
    }
    if result.rows.is_empty() {
        return Err("Include column names and at least one data row".into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn import_keeps_null_empty_and_quoted_text_distinct() {
        let parsed = parse(b"id,name,note\r\n1,,\\N\r\n2,\"a\nb\",\"\\N\"", false).unwrap();
        for tab in [false, true] {
            let round_trip = parse(editable(&parsed, tab).unwrap().as_bytes(), tab).unwrap();
            assert_eq!(round_trip.rows, parsed.rows);
        }
        assert_eq!(
            parsed.rows[0],
            [Some("1".into()), Some(String::new()), None]
        );
        assert_eq!(
            parsed.rows[1],
            [Some("2".into()), Some("a\nb".into()), Some("\\N".into())]
        );
        assert_eq!(parse(b"a\tb\n1\t2", true).unwrap().columns, ["a", "b"]);
    }
    #[test]
    fn reject_entire_input_when_last_record_is_invalid() {
        for text in ["a,a\n1,2", "a,b\n1,2\n3", "a\n1\n\"unterminated", "a\n"] {
            assert!(parse(text.as_bytes(), false).is_err());
        }
        assert!(parse(&vec![b'a'; MAX_BYTES + 1], false).is_err());
    }

    #[test]
    fn ranges_count_logical_records_and_validate_the_complete_archive() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.csv.gz");
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder
            .write_all(b"id,label\n1,\"two\nlines\"\n2,\\N\n3,\"\\N\"\n")
            .unwrap();
        for i in 4..=1002 {
            writeln!(encoder, "{i},item").unwrap();
        }
        let mut bytes = encoder.finish().unwrap();
        std::fs::write(&path, &bytes).unwrap();
        let cancel = Cancellation::default();
        let read = |s| read_range(&path, false, s, &cancel);
        let batch = read("2-3").unwrap();
        assert_eq!((batch.first, batch.last, batch.total), (2, 3, 1002));
        assert_eq!(
            parse(batch.text.as_bytes(), false).unwrap().rows,
            [
                vec![Some("2".into()), None],
                vec![Some("3".into()), Some("\\N".into())],
            ]
        );
        assert_eq!(read("1002").unwrap().last, 1002);
        assert_eq!(read("").unwrap().last, 1002);
        assert_eq!(read("2-1002").unwrap().first, 2);
        for invalid in ["1-10001", "10-9", "0", "1-", "1000-1003", "1-2-3"] {
            assert!(read(invalid).is_err());
        }
        bytes.pop();
        std::fs::write(&path, &bytes).unwrap();
        assert!(read("1").is_err());
    }
    #[test]
    fn review_refuses_inconsistent_width_outside_the_requested_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.tsv");
        std::fs::write(&path, "a\tb\n1\tok\n2\n").unwrap();
        assert!(read_range(&path, true, "1", &Cancellation::default()).is_err());
    }
}
