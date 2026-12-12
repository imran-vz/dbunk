//! Restrict the row reader to flat, local columns. Validate footer and group
//! sizes before asking the decoder to allocate buffers for a page.
use super::*;
use parquet::{
    file::reader::{FileReader, SerializedFileReader},
    record::{reader::RowIter, Field},
};
use std::io::SeekFrom;

const BAD: &str = "Invalid, incomplete or oversized Parquet table";
const TYPES: &str = "Use flat Parquet text, integer, boolean or floating point columns";
pub(super) struct Table {
    header: Option<Row>,
    rows: RowIter<'static>,
    remaining: u64,
}

pub(super) fn open(file: &File) -> Result<Table, String> {
    let mut file = file.try_clone().map_err(|_| FILE)?;
    let len = file.metadata().map_err(|_| FILE)?.len();
    let mut footer = [0; 8];
    let mut magic = [0; 4];
    file.read_exact(&mut magic).map_err(|_| BAD)?;
    file.seek(SeekFrom::End(-8)).map_err(|_| BAD)?;
    file.read_exact(&mut footer).map_err(|_| BAD)?;
    let size = u32::from_le_bytes(footer[..4].try_into().unwrap()) as u64;
    if &magic != b"PAR1" || &footer[4..] != b"PAR1" || size > 32 * 1024 * 1024 || size + 12 > len {
        return Err(BAD.into());
    }
    let reader = SerializedFileReader::new(file).map_err(|_| BAD)?;
    let meta = reader.metadata();
    let schema = meta.file_metadata().schema_descr();
    let remaining = u64::try_from(meta.file_metadata().num_rows()).map_err(|_| BAD)?;
    if remaining > MAX_ROWS
        || !(1..=4096).contains(&schema.num_columns())
        || meta.num_row_groups() > 65536
    {
        return Err(BAD.into());
    }
    let mut header = vec![];
    for col in schema.columns() {
        if col.max_rep_level() != 0 || col.path().parts().len() != 1 {
            return Err(TYPES.into());
        }
        header.push(Some(col.name().to_owned()));
    }
    let mut total = 0;
    let mut expanded = 0;
    for group in meta.row_groups() {
        if !(0..=MAX_ROWS as i64).contains(&group.num_rows()) || group.num_columns() != header.len()
        {
            return Err(BAD.into());
        }
        total += group.num_rows() as u64;
        let mut bytes = 0;
        for col in group.columns() {
            let start = col
                .dictionary_page_offset()
                .unwrap_or(col.data_page_offset());
            if col.file_path().is_some()
                || col.num_values() != group.num_rows()
                || start < 4
                || start > col.data_page_offset()
                || !(0..=128 * 1024 * 1024).contains(&col.compressed_size())
                || start as u64 + col.compressed_size() as u64 > len - size - 8
                || !(0..=128 * 1024 * 1024).contains(&col.uncompressed_size())
            {
                return Err(BAD.into());
            }
            bytes += col.uncompressed_size() as u64;
        }
        if bytes > 256 * 1024 * 1024 {
            return Err(BAD.into());
        }
        expanded += bytes;
        if expanded > MAX_FILE {
            return Err(LARGE.into());
        }
    }
    if total != remaining {
        return Err(BAD.into());
    }
    let rows = RowIter::from_file_into(Box::new(reader)).with_batch_size(64);
    Ok(Table {
        header: Some(header),
        rows,
        remaining,
    })
}

impl Rows for Table {
    fn next(&mut self) -> Result<Option<Row>, String> {
        if let Some(names) = self.header.take() {
            return Ok(Some(names));
        }
        let Some(row) = self.rows.next() else {
            return if self.remaining == 0 {
                Ok(None)
            } else {
                Err(BAD.into())
            };
        };
        self.remaining = self.remaining.checked_sub(1).ok_or(BAD)?;
        let mut values = Vec::new();
        for (_, cell) in row.map_err(|_| BAD)?.into_columns() {
            values.push(match cell {
                Field::Null => None,
                Field::Str(value) => Some(value),
                Field::Float(value) => Some(value.to_string()),
                Field::Double(value) => Some(value.to_string()),
                Field::Bool(_)
                | Field::Byte(_)
                | Field::Short(_)
                | Field::Int(_)
                | Field::Long(_)
                | Field::UByte(_)
                | Field::UShort(_)
                | Field::UInt(_)
                | Field::ULong(_) => Some(cell.to_string()),
                _ => return Err(TYPES.into()),
            });
        }
        Ok(Some(values))
    }
}
