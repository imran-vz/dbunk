//! The driver boundary is nullable text. Preserve its exact values, including
//! leading zeros and large integers, rather than inferring a schema from a page.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use parquet::{
    basic::{Compression, LogicalType, Repetition, Type as Physical},
    data_type::{ByteArray, ByteArrayType},
    file::{
        properties::{EnabledStatistics, WriterProperties},
        writer::SerializedFileWriter,
    },
    schema::types::Type,
};
use std::io;

type Output<'a> = &'a mut (dyn Write + Send);

pub(super) struct Encoder<'a> {
    columns: &'a [String],
    kind: Kind<'a>,
}

enum Kind<'a> {
    Text(Output<'a>, Format),
    Array(Output<'a>, bool),
    Workbook(Output<'a>, Box<crate::xlsx_native::stream::Writer>),
    Parquet(Box<Parquet<'a>>),
}

impl<'a> Encoder<'a> {
    pub(super) fn new(out: Output<'a>, format: Format, columns: &'a [String]) -> io::Result<Self> {
        validate(columns).map_err(io::Error::other)?;
        match format {
            Format::Csv | Format::Tsv => delimited(
                out,
                matches!(format, Format::Tsv),
                columns.iter().map(|s| Some(s.as_str())),
            )?,
            Format::Xml => {
                out.write_all(b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<table><columns>")?;
                for name in columns {
                    element(out, "column", name)?;
                }
                out.write_all(b"</columns>\n")?;
            }
            Format::Parquet => {
                return Ok(Self {
                    columns,
                    kind: Kind::Parquet(Box::new(Parquet::new(out, columns)?)),
                })
            }
            Format::Json => {
                out.write_all(b"[\n")?;
                return Ok(Self {
                    columns,
                    kind: Kind::Array(out, true),
                });
            }
            Format::Xlsx => {
                let file = crate::xlsx_native::stream::Writer::new(columns)?;
                return Ok(Self {
                    columns,
                    kind: Kind::Workbook(out, Box::new(file)),
                });
            }
            Format::JsonLines => {}
        }
        Ok(Self {
            columns,
            kind: Kind::Text(out, format),
        })
    }

    pub(super) fn push(&mut self, row: &Row, cancel: &Cancellation) -> io::Result<()> {
        if cancel.is_cancelled() {
            return Err(io::Error::other(CANCELLED));
        }
        if row.len() != self.columns.len() {
            return Err(io::Error::other(BAD_WIDTH));
        }
        match &mut self.kind {
            Kind::Array(out, first) => {
                if !*first {
                    out.write_all(b",")?;
                }
                *first = false;
                write_row(*out, Format::Json, self.columns, row)
            }
            Kind::Workbook(_, file) => file.push(row),
            Kind::Text(out, Format::Xml) => {
                out.write_all(b"<row>")?;
                for cell in row {
                    match cell {
                        None => out.write_all(b"<null/>")?,
                        Some(v) => element(*out, "cell", v)?,
                    }
                }
                out.write_all(b"</row>\n")
            }
            Kind::Text(out, format) => write_row(*out, *format, self.columns, row),
            Kind::Parquet(file) => file.push(row, cancel),
        }
    }

    pub(super) fn finish(self, cancel: &Cancellation) -> io::Result<()> {
        match self.kind {
            Kind::Array(out, _) => out.write_all(b"]\n"),
            Kind::Workbook(out, file) => file.finish(out, cancel.interrupted()),
            Kind::Text(out, Format::Xml) => out.write_all(b"</table>\n"),
            Kind::Text(..) => Ok(()),
            Kind::Parquet(mut file) => {
                file.flush(cancel)?;
                file.writer.close().map_err(io::Error::other)?;
                Ok(())
            }
        }
    }
}

fn element(out: Output<'_>, name: &str, value: &str) -> io::Result<()> {
    if value
        .chars()
        .any(|ch| matches!(ch,'\0'..='\x08'|'\x0b'|'\x0c'|'\x0e'..='\x1f'|'\u{fffe}'|'\u{ffff}'))
    {
        // XML 1.0 forbids these even as numeric character references.
        write!(out, "<{name}64>{}</{name}64>", STANDARD.encode(value))
    } else {
        write!(
            out,
            "<{name}>{}</{name}>",
            quick_xml::escape::escape(value).replace('\r', "&#13;")
        )
    }
}

struct Parquet<'a> {
    writer: SerializedFileWriter<Output<'a>>,
    rows: Vec<Row>,
    bytes: usize,
    metadata_per_group: usize,
}

impl<'a> Parquet<'a> {
    fn new(out: Output<'a>, columns: &[String]) -> io::Result<Self> {
        let fields = columns
            .iter()
            .map(|name| {
                Type::primitive_type_builder(name, Physical::BYTE_ARRAY)
                    .with_repetition(Repetition::OPTIONAL)
                    .with_logical_type(Some(LogicalType::String))
                    .build()
                    .map(Into::into)
                    .map_err(io::Error::other)
            })
            .collect::<io::Result<_>>()?;
        let schema = Type::group_type_builder("table")
            .with_fields(fields)
            .build()
            .map_err(io::Error::other)?;
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_dictionary_enabled(false)
            .set_statistics_enabled(EnabledStatistics::None)
            .build();
        let writer = SerializedFileWriter::new(out, schema.into(), props.into())
            .map_err(io::Error::other)?;
        Ok(Self {
            writer,
            rows: Vec::new(),
            bytes: 0,
            metadata_per_group: columns.iter().map(|s| s.len() + 128).sum(),
        })
    }

    fn push(&mut self, row: &Row, cancel: &Cancellation) -> io::Result<()> {
        let bytes = std::mem::size_of_val(row.as_slice())
            + row.iter().flatten().map(String::len).sum::<usize>();
        if bytes > 16 * MIB {
            return Err(io::Error::other(TOO_WIDE));
        }
        if self.bytes + bytes > 4 * MIB || self.rows.len() >= 4096 {
            self.flush(cancel)?;
        }
        self.rows.push(row.clone());
        self.bytes += bytes;
        Ok(())
    }

    fn flush(&mut self, cancel: &Cancellation) -> io::Result<()> {
        let Some(first) = self.rows.first() else {
            return Ok(());
        };
        if (self.writer.flushed_row_groups().len() + 1) * self.metadata_per_group > 16 * MIB {
            return Err(io::Error::other(
                "Parquet metadata exceeds the export limit. Split this export into smaller files.",
            ));
        }
        let mut group = self.writer.next_row_group().map_err(io::Error::other)?;
        for i in 0..first.len() {
            if cancel.is_cancelled() {
                return Err(io::Error::other(CANCELLED));
            }
            let mut column = group
                .next_column()
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other(BAD_WIDTH))?;
            let mut values = Vec::with_capacity(self.rows.len());
            let mut levels = Vec::with_capacity(self.rows.len());
            for row in &self.rows {
                levels.push(i16::from(row[i].is_some()));
                if let Some(v) = &row[i] {
                    values.push(ByteArray::from(v.as_str()));
                }
            }
            column
                .typed::<ByteArrayType>()
                .write_batch(&values, Some(&levels), None)
                .map_err(io::Error::other)?;
            column.close().map_err(io::Error::other)?;
        }
        group.close().map_err(io::Error::other)?;
        self.rows.clear();
        self.bytes = 0;
        Ok(())
    }
}
