//! Small, fully reviewed imports. Reuse the streaming parser's quoted NULL
//! semantics and bound input before creating the editable snapshot.
use super::dataset::Dataset;
use crate::postgres::transfer::csv::{CsvCell, CsvOptions, Parser};
use std::{collections::HashSet, io::Read, path::Path};

pub const MAX_BYTES: usize = 1024 * 1024;
const LIMIT: &str = "Select at most 1 MiB, 1000 rows and 100,000 cells for review";

pub fn read_text(path: &Path, tab: bool) -> Result<String, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| "Choose a readable CSV or TSV file")?;
    let metadata = file
        .metadata()
        .map_err(|_| "Cannot inspect the selected file")?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err(LIMIT.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read all rows")?;
    let parsed = parse(&bytes, tab)?;
    validate_editor_text(&parsed)?;
    String::from_utf8(bytes).map_err(|_| "Use UTF-8 text".into())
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
        || data.rows.len() > 1000
        || data.columns.len().saturating_mul(data.rows.len()) > 100_000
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
            if result.rows.len() >= 1000 || (result.rows.len() + 1) * cells.len() > 100_000 {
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
}
