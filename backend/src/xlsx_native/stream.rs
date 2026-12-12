//! A single-sheet SpreadsheetML stream. Every source cell has a position.
//! An absent value is a blank cell, an empty string is an explicit inline
//! string. No shared-string table or worksheet-sized buffer is needed.
use super::{
    archive, check_cancel, xml, Limit, MaterializedSheet, XlsxError, MAX_COLUMNS, MAX_RECORD_BYTES,
};
use std::{
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    sync::atomic::{AtomicBool, Ordering},
};
use zip::{write::SimpleFileOptions, ZipArchive, ZipWriter};

pub(super) const MARKER: &[u8] = b"dbunk-table-v1";
pub(super) const SHEET: &str = "xl/worksheets/sheet1.xml";
const XML_START: &str =
    "<worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>\n";
const XML_END: &str = "</sheetData></worksheet>\n";
const TEXT: &str = " t=\"inlineStr\"><is><t xml:space=\"preserve\">";
const END: &str = "</t></is></c>\n";
const MAX_ROW: u32 = 1_048_576;
const MAX_UNITS: usize = 32767;
const PARTS: [(&str, &str); 4] = [
    (
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
    ),
    (
        "xl/workbook.xml",
        r#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Export" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
    ),
    (
        "xl/_rels/workbook.xml.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
    ),
];

fn column(mut n: usize) -> String {
    let mut name = String::new();
    while n > 0 {
        n -= 1;
        name.insert(0, char::from(b'A' + (n % 26) as u8));
        n /= 26;
    }
    name
}

// Escape literal Excel escape sequences too. Physical line boundaries are
// reserved for bounded reads and never occur inside encoded text.
fn escaped(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len());
    for (i, ch) in text.char_indices() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\n' => out.push_str("&#10;"),
            '_' if text.as_bytes().get(i..i + 7).is_some_and(|s| {
                s[1] == b'x' && s[6] == b'_' && s[2..6].iter().all(u8::is_ascii_hexdigit)
            }) =>
            {
                out.push_str("_x005F_")
            }
            '\0'..='\u{1f}' | '\u{fffe}' | '\u{ffff}' => {
                write!(out, "_x{:04X}_", ch as u32).unwrap()
            }
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) struct Writer {
    zip: ZipWriter<BufWriter<File>>,
    columns: Vec<String>,
    row: u32,
}

impl Writer {
    pub(crate) fn new(columns: &[String]) -> io::Result<Self> {
        // The outer output may itself be a ZIP member. Only the anonymous
        // workbook needs seeking to finalize its compressed entry sizes.
        let mut zip = ZipWriter::new(BufWriter::new(tempfile::tempfile()?));
        zip.set_comment(std::str::from_utf8(MARKER).unwrap());
        let options =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in PARTS {
            zip.start_file(name, options)?;
            zip.write_all(content.as_bytes())?;
        }
        zip.start_file(SHEET, options)?;
        zip.write_all(XML_START.as_bytes())?;
        let mut writer = Self {
            zip,
            columns: (1..=columns.len()).map(column).collect(),
            row: 0,
        };
        writer.write(columns.iter().map(|name| Some(name.as_str())))?;
        Ok(writer)
    }

    pub(crate) fn push(&mut self, row: &[Option<String>]) -> io::Result<()> {
        self.write(row.iter().map(Option::as_deref))
    }

    fn write<'a>(&mut self, cells: impl Iterator<Item = Option<&'a str>>) -> io::Result<()> {
        if self.row >= MAX_ROW {
            return Err(io::Error::other(
                "XLSX supports up to 1,048,575 data rows per file. Choose a split ZIP.",
            ));
        }
        self.row += 1;
        writeln!(self.zip, "<row r=\"{}\">", self.row)?;
        for (col, cell) in self.columns.iter().zip(cells) {
            write!(self.zip, "<c r=\"{col}{}\"", self.row)?;
            if let Some(value) = cell {
                if value.encode_utf16().take(MAX_UNITS + 1).count() > MAX_UNITS {
                    return Err(io::Error::other(
                        "XLSX cell exceeds 32,767 UTF-16 units. Choose another format.",
                    ));
                }
                write!(self.zip, "{TEXT}{}{END}", escaped(value))?;
            } else {
                self.zip.write_all(b"/>\n")?;
            }
        }
        self.zip.write_all(b"</row>\n")
    }

    pub(crate) fn finish(mut self, output: &mut dyn Write, cancel: &AtomicBool) -> io::Result<()> {
        self.zip.write_all(XML_END.as_bytes())?;
        let mut file = self.zip.finish()?;
        file.rewind()?;
        let mut buffer = [0; 64 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::other("Workbook export cancelled"));
            }
            let n = file.get_mut().read(&mut buffer)?;
            if n == 0 {
                return Ok(());
            }
            output.write_all(&buffer[..n])?;
        }
    }
}

// The marker selects a grammar, never a trust level. Accept only the
// canonical metadata, coordinates, column count and escaped scalar syntax.
pub(super) fn read<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    null: &str,
    out: &mut impl Write,
    cancel: &AtomicBool,
) -> Result<MaterializedSheet, XlsxError> {
    use XlsxError::{InvalidWorkbook as Bad, OutputIo};
    if archive.len() != PARTS.len() + 1 {
        return Err(Bad);
    }
    for (name, expected) in PARTS {
        if archive::part(archive, name, expected.len(), cancel)? != expected.as_bytes() {
            return Err(Bad);
        }
    }
    let entry = archive.by_name(SHEET).map_err(|_| Bad)?;
    let mut input = BufReader::new(entry.take(u32::MAX as u64));
    let mut line = String::new();
    let mut next = |s: &mut String| -> Result<(), XlsxError> {
        check_cancel(cancel)?;
        s.clear();
        let mut limited = (&mut input).take((MAX_UNITS * 7 + 128) as u64);
        limited.read_line(s).map_err(|_| Bad)?;
        if limited.limit() == 0 || !s.ends_with('\n') {
            return Err(Bad);
        }
        Ok(())
    };
    let mut output = BufWriter::new(out);
    let mut columns = Vec::new();
    let mut rows = 0_u32;
    next(&mut line)?;
    if line != XML_START {
        return Err(Bad);
    }
    loop {
        next(&mut line)?;
        if line == XML_END {
            break;
        }
        rows += 1;
        if rows > MAX_ROW || line != format!("<row r=\"{rows}\">\n") {
            return Err(Bad);
        }
        let mut bytes = 0;
        let mut i = 0;
        loop {
            next(&mut line)?;
            if line == "</row>\n" {
                break;
            }
            if i >= MAX_COLUMNS {
                return Err(XlsxError::Limit(Limit::Columns));
            }
            if rows == 1 {
                columns.push(column(i + 1));
            }
            let name = columns.get(i).ok_or(Bad)?;
            let content = line
                .strip_prefix(&format!("<c r=\"{name}{rows}\""))
                .ok_or(Bad)?;
            if i != 0 {
                output.write_all(b",").map_err(|_| OutputIo)?;
            }
            if content == "/>\n" && rows > 1 {
                bytes += null.len() + 1;
                output.write_all(null.as_bytes()).map_err(|_| OutputIo)?;
            } else {
                let raw = content
                    .strip_prefix(TEXT)
                    .and_then(|s| s.strip_suffix(END))
                    .ok_or(Bad)?;
                let value = quick_xml::escape::unescape(raw).map_err(|_| Bad)?;
                let value = xml::decode_excel_text(value.into_owned(), true)?;
                if value.encode_utf16().count() > MAX_UNITS
                    || escaped(&value) != raw
                    || (rows == 1 && value.trim().is_empty())
                {
                    return Err(Bad);
                }
                bytes += value.len() + 3 + value.matches('"').count();
                write!(output, "\"{}\"", value.replace('"', "\"\"")).map_err(|_| OutputIo)?;
            }
            if bytes > MAX_RECORD_BYTES {
                return Err(XlsxError::Limit(Limit::Record));
            }
            i += 1;
        }
        if i == 0 || i != columns.len() {
            return Err(Bad);
        }
        output.write_all(b"\n").map_err(|_| OutputIo)?;
    }
    if rows == 0 || !input.fill_buf().map_err(|_| Bad)?.is_empty() || input.get_ref().limit() == 0 {
        return Err(Bad);
    }
    output.flush().map_err(|_| OutputIo)?;
    Ok(MaterializedSheet {
        rows: u64::from(rows - 1),
        columns: columns.len() as u16,
        header_detected: true,
        cached_formula_cells: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    static RUNNING: AtomicBool = AtomicBool::new(false);
    #[test]
    fn an_independent_excel_reader_sees_text_and_never_a_formula() {
        use calamine::{Reader, Xlsx};
        let mut writer =
            Writer::new(&["number".into(), "caption".into(), "expression".into()]).unwrap();
        writer
            .push(&[
                Some("007".into()),
                Some("雪<&>".into()),
                Some("=1+2".into()),
            ])
            .unwrap();
        let mut bytes = Vec::new();
        writer.finish(&mut bytes, &RUNNING).unwrap();
        let mut workbook = Xlsx::new(io::Cursor::new(bytes)).unwrap();
        let cells = workbook.worksheet_range("Export").unwrap();
        assert_eq!(cells[(1, 0)].to_string(), "007");
        assert_eq!(cells[(1, 1)].to_string(), "雪<&>");
        assert_eq!(cells[(1, 2)].to_string(), "=1+2");
        assert!(workbook.worksheet_formula("Export").unwrap().is_empty());
    }

    #[test]
    fn field_limits_count_surrogates_and_finalization_checks_cancellation() {
        let mut writer = Writer::new(&["test".into()]).unwrap();
        writer.push(&[Some("🚀".repeat(16_383))]).unwrap();
        assert!(writer.push(&[Some("🚀".repeat(16_384))]).is_err());
        let mut output = Vec::new();
        assert!(writer.finish(&mut output, &AtomicBool::new(true)).is_err());
        assert!(output.is_empty());
    }
}
