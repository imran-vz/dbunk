//! Consume only split table exports. A member never supplies a filesystem
//! path. The complete archive and every member must agree on the layout.
use super::*;
use crate::backend::table_stream::{
    parts::{Manifest, INDEX, MAX_PARTS},
    Format,
};
use std::io::SeekFrom;
use zip::ZipArchive;

const BAD: &str = "Choose an intact split table ZIP with matching parts and table.json";
const SCRATCH: &str = "Could not stage the next ZIP part. Check temporary disk space";
const INDEX_LIMIT: u64 = 8 * 1024 * 1024;

pub(super) struct Parts<'a> {
    archive: ZipArchive<File>,
    manifest: Manifest,
    cancel: &'a Cancellation,
    number: u64,
    header: bool,
    current: Option<Input<'a>>,
    remaining: u64,
}

// Bound the directory before zip allocates it. Our exporter never writes a
// comment or multi-disk archive. ZIP64 may be needed for offsets over 4 GiB.
fn directory(file: &mut File, len: u64) -> Result<(), String> {
    let mut end = [0u8; 22];
    file.seek(SeekFrom::End(-22)).map_err(|_| BAD)?;
    file.read_exact(&mut end).map_err(|_| BAD)?;
    let count = u16::from_le_bytes([end[10], end[11]]);
    let size = u32::from_le_bytes(end[12..16].try_into().unwrap()) as u64;
    if &end[..4] != b"PK\x05\x06"
        || end[4..8] != [0; 4]
        || end[8..10] != end[10..12]
        || end[20..] != [0; 2]
        || !(2..=MAX_PARTS as u16 + 1).contains(&count)
        || size > INDEX_LIMIT
        || size + 22 > len
    {
        return Err(BAD.into());
    }
    let offset = u32::from_le_bytes(end[16..20].try_into().unwrap());
    if offset == u32::MAX {
        let mut block = [0u8; 76];
        file.seek(SeekFrom::End(-98)).map_err(|_| BAD)?;
        file.read_exact(&mut block).map_err(|_| BAD)?;
        let field = |at| u64::from_le_bytes(block[at..at + 8].try_into().unwrap());
        if &block[..4] != b"PK\x06\x06"
            || &block[56..60] != b"PK\x06\x07"
            || field(24) != u64::from(count)
            || field(32) != u64::from(count)
            || field(40) != size
            || field(48).checked_add(size) != Some(len - 98)
            || field(64) != len - 98
        {
            return Err(BAD.into());
        }
    } else if u64::from(offset) + size + 22 != len {
        return Err(BAD.into());
    }
    Ok(())
}

impl<'a> Parts<'a> {
    pub(super) fn open(file: &File, len: u64, cancel: &'a Cancellation) -> Result<Self, String> {
        let mut file = file.try_clone().map_err(|_| FILE)?;
        directory(&mut file, len)?;
        let mut archive = ZipArchive::with_config(
            zip::read::Config {
                archive_offset: zip::read::ArchiveOffset::Known(0),
            },
            file,
        )
        .map_err(|_| BAD)?;
        if !(2..=MAX_PARTS as usize + 1).contains(&archive.len()) {
            return Err(BAD.into());
        }
        let last = archive.len() - 1;
        let manifest: Manifest = {
            let member = archive.by_index(last).map_err(|_| BAD)?;
            if member.name_raw() != INDEX.as_bytes()
                || !member.is_file()
                || member.encrypted()
                || member.size() > INDEX_LIMIT
            {
                return Err(BAD.into());
            }
            let mut bytes = Vec::new();
            member
                .take(INDEX_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| BAD)?;
            if bytes.len() as u64 > INDEX_LIMIT {
                return Err(BAD.into());
            }
            serde_json::from_slice(&bytes).map_err(|_| BAD)?
        };
        if manifest.version != 1
            || manifest.rows > MAX_ROWS
            || manifest.columns.len() > 4096
            || manifest.rows_per_file == 0
            || manifest.rows_per_file > MAX_ROWS
            || manifest.rows.div_ceil(manifest.rows_per_file).max(1) != last as u64
        {
            return Err(BAD.into());
        }
        let mut expanded = 0;
        let mut end = 0;
        let directory = archive.central_directory_start();
        for i in 0..=last {
            check(cancel)?;
            let entry = archive.by_index(i).map_err(|_| BAD)?;
            if !entry.is_file()
                || entry.is_symlink()
                || entry.encrypted()
                || entry.header_start() != end
                || (i < last && entry.name_raw() != manifest.format.part(i as u64 + 1).as_bytes())
            {
                return Err(BAD.into());
            }
            end = entry
                .data_start()
                .checked_add(entry.compressed_size())
                .ok_or(BAD)?;
            expanded += entry.size().min(MAX_FILE + 1);
            if expanded > MAX_FILE {
                return Err(LARGE.into());
            }
        }
        if end != directory {
            return Err(BAD.into());
        }
        Ok(Self {
            archive,
            manifest,
            cancel,
            number: 0,
            header: true,
            current: None,
            remaining: 0,
        })
    }

    fn load(&mut self) -> Result<(), String> {
        let mut entry = self
            .archive
            .by_index(self.number as usize)
            .map_err(|_| BAD)?;
        let mut file = tempfile::tempfile().map_err(|_| SCRATCH)?;
        let mut copied = 0;
        let mut buf = [0; CHUNK];
        loop {
            check(self.cancel)?;
            let n = entry.read(&mut buf).map_err(|_| BAD)?;
            if n == 0 {
                break;
            }
            copied += n as u64;
            if copied > entry.size() {
                return Err(BAD.into());
            }
            file.write_all(&buf[..n]).map_err(|_| SCRATCH)?;
        }
        if copied != entry.size() {
            return Err(BAD.into());
        }
        file.rewind().map_err(|_| SCRATCH)?;
        let format = self.manifest.format;
        // Empty JSON formats have no header. The manifest carries the
        // names, but the only part must still be a complete empty document.
        if self.manifest.rows == 0 && matches!(format, Format::Json | Format::JsonLines) {
            let expected = if matches!(format, Format::Json) {
                b"[\n]\n".as_slice()
            } else {
                &[]
            };
            let mut bytes = Vec::new();
            file.take(5).read_to_end(&mut bytes).map_err(|_| BAD)?;
            if bytes != expected {
                return Err(BAD.into());
            }
            self.number += 1;
            return Ok(());
        }
        let options = CsvOptions {
            delimiter: if matches!(format, Format::Tsv) {
                "\t"
            } else {
                ","
            }
            .into(),
            ..Default::default()
        };
        let records = match format {
            Format::Csv | Format::Tsv => Records::delimited(Box::new(file), &options)?,
            Format::Xlsx => {
                let csv = crate::backend::csv_transfers::workbook_table(
                    file,
                    &options.null_token,
                    self.cancel,
                )?;
                Records::delimited(Box::new(csv), &options)?
            }
            _ => Records::Structured(structured::open(
                format.extension(),
                &file,
                Box::new(file.try_clone().map_err(|_| SCRATCH)?),
                false,
            )?),
        };
        let mut input = Input {
            records,
            cancel: self.cancel,
            expanded: 0,
            number: 0,
            null: options.null_token,
        };
        if input.header()? != self.manifest.columns {
            return Err(BAD.into());
        }
        let size = self.manifest.rows_per_file;
        self.remaining = size.min(self.manifest.rows - self.number * size);
        self.current = Some(input);
        self.number += 1;
        Ok(())
    }
}
impl structured::Rows for Parts<'_> {
    fn next(&mut self) -> Result<Option<structured::Row>, String> {
        if self.header {
            self.header = false;
            return Ok(Some(
                self.manifest.columns.iter().cloned().map(Some).collect(),
            ));
        }
        loop {
            if let Some(input) = &mut self.current {
                if let Some(row) = input.record()? {
                    if row.len() != self.manifest.columns.len() || self.remaining == 0 {
                        return Err(BAD.into());
                    }
                    self.remaining -= 1;
                    return Ok(Some(
                        row.into_iter()
                            .map(|v| (v.quoted || v.value != input.null).then_some(v.value))
                            .collect(),
                    ));
                }
                if self.remaining != 0 {
                    return Err(BAD.into());
                }
                self.current = None;
            }
            if self.number as usize == self.archive.len() - 1 {
                return Ok(None);
            }
            self.load()?;
        }
    }
}
