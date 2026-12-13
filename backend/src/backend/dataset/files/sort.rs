//! External merge sort. At most one unnamed scratch file per occupied binary
//! level. A merge reads two records at a time, independent of input size.
use super::{check, Cancellation, MAX_ROWS};
use crate::postgres::transfer::csv::{CsvCell, CsvOptions, MAX_COLUMNS, MAX_RECORD_BYTES};
use std::{
    cmp::Ordering,
    fs::File,
    io::{BufReader, BufWriter, Read, Seek, Write},
};

const MAX_ENCODED: usize = MAX_RECORD_BYTES + 4 * MAX_COLUMNS;
const RUN_BYTES: usize = 16 * 1024 * 1024;
const SCRATCH: &str = "Could not read or write private comparison data. Check temporary disk space";
const DUPLICATE: &str = "The selected key does not uniquely identify each row";
const NULL: u32 = u32::MAX;
// File records fit in 24 bits. The leading byte identifies SQLite storage
// for comparisons of two SQLite pins. Untyped inputs leave it zero.
const LENGTH_MASK: u32 = 0x00ff_ffff;
const _: () = assert!(MAX_ENCODED <= LENGTH_MASK as usize);

/// Key cells come first, in the requested key order, then all other cells
/// in the first file's order. Lengths distinguish composite key boundaries,
/// empty strings, embedded separators, and SQL NULL without hashes.
pub(super) struct Record {
    bytes: Vec<u8>,
    key_len: usize,
}

impl Record {
    pub(super) fn new(
        cells: Vec<CsvCell>,
        indices: &[usize],
        keys: usize,
        options: &CsvOptions,
    ) -> Result<Self, String> {
        Self::classified(cells, indices, keys, options, "")
    }

    pub(super) fn classified(
        cells: Vec<CsvCell>,
        indices: &[usize],
        keys: usize,
        options: &CsvOptions,
        storage: &str,
    ) -> Result<Self, String> {
        if cells.len() != indices.len() || (!storage.is_empty() && storage.len() != cells.len()) {
            return Err("A comparison row does not match the header width".into());
        }
        let size = cells.iter().map(|c| 4 + c.value.len()).sum::<usize>();
        if size > MAX_ENCODED {
            return Err("Comparison row exceeds the size limit".into());
        }
        let mut bytes = Vec::with_capacity(size);
        let mut key_len = 0;
        for (pos, &index) in indices.iter().enumerate() {
            let cell = &cells[index];
            if cell.is_null(options) {
                if pos < keys {
                    return Err("Choose comparison keys without NULL values".into());
                }
                bytes.extend(NULL.to_be_bytes());
            } else {
                let tag = storage.as_bytes().get(index).copied().unwrap_or_default();
                let size = (u32::from(tag) << 24) | cell.value.len() as u32;
                bytes.extend(size.to_be_bytes());
                bytes.extend_from_slice(cell.value.as_bytes());
            }
            if pos + 1 == keys {
                key_len = bytes.len();
            }
        }
        Ok(Self { bytes, key_len })
    }

    pub(super) fn key(&self) -> &[u8] {
        &self.bytes[..self.key_len]
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }

    pub(super) fn cells(&self, order: &[usize]) -> Result<Vec<Option<&str>>, String> {
        Ok(self.decode(order)?.0)
    }

    pub(super) fn decode(&self, order: &[usize]) -> Result<(Vec<Option<&str>>, String), String> {
        let mut cells = vec![None; order.len()];
        let mut tags = vec![b'N'; order.len()];
        let mut typed = false;
        let mut bytes = self.bytes.as_slice();
        for &column in order {
            let Some((size, tail)) = bytes.split_first_chunk::<4>() else {
                return Err(SCRATCH.into());
            };
            let size = u32::from_be_bytes(*size);
            bytes = tail;
            if size != NULL {
                let tag = (size >> 24) as u8;
                if tag != 0 {
                    tags[column] = tag;
                    typed = true;
                }
                let (text, tail) = bytes
                    .split_at_checked((size & LENGTH_MASK) as usize)
                    .ok_or(SCRATCH)?;
                cells[column] = Some(std::str::from_utf8(text).map_err(|_| SCRATCH)?);
                bytes = tail;
            }
        }
        if !bytes.is_empty() {
            return Err(SCRATCH.into());
        }
        let storage = if typed {
            String::from_utf8(tags).map_err(|_| SCRATCH)?
        } else {
            String::new()
        };
        Ok((cells, storage))
    }

    fn write(&self, file: &mut BufWriter<File>) -> Result<(), String> {
        file.write_all(&(self.key_len as u32).to_le_bytes())
            .and_then(|_| file.write_all(&(self.bytes.len() as u32).to_le_bytes()))
            .and_then(|_| file.write_all(&self.bytes))
            .map_err(|_| SCRATCH.into())
    }
}

pub(super) struct Run {
    reader: BufReader<File>,
    remaining: u64,
}

impl Run {
    fn writer() -> Result<BufWriter<File>, String> {
        tempfile::tempfile()
            .map(|file| BufWriter::with_capacity(64 * 1024, file))
            .map_err(|_| SCRATCH.into())
    }

    fn finish(writer: BufWriter<File>, remaining: u64) -> Result<Self, String> {
        let mut file = writer.into_inner().map_err(|_| SCRATCH)?;
        file.rewind().map_err(|_| SCRATCH)?;
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, file),
            remaining,
        })
    }

    pub(super) fn next(&mut self) -> Result<Option<Record>, String> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut word = [0; 4];
        self.reader.read_exact(&mut word).map_err(|_| SCRATCH)?;
        let key_len = u32::from_le_bytes(word) as usize;
        self.reader.read_exact(&mut word).map_err(|_| SCRATCH)?;
        let len = u32::from_le_bytes(word) as usize;
        if key_len < 4 || len > MAX_ENCODED || key_len > len {
            return Err(SCRATCH.into());
        }
        let mut bytes = vec![0; len];
        self.reader.read_exact(&mut bytes).map_err(|_| SCRATCH)?;
        self.remaining -= 1;
        Ok(Some(Record { bytes, key_len }))
    }

    fn merge(mut self, mut right: Self, cancel: &Cancellation) -> Result<Self, String> {
        let count = self.remaining + right.remaining;
        let mut writer = Self::writer()?;
        let mut a = self.next()?;
        let mut b = right.next()?;
        loop {
            check(cancel)?;
            match compare(a.as_ref(), b.as_ref()) {
                None => break,
                Some(Ordering::Equal) => return Err(DUPLICATE.into()),
                Some(Ordering::Less) => {
                    a.take().ok_or(SCRATCH)?.write(&mut writer)?;
                    a = self.next()?;
                }
                Some(Ordering::Greater) => {
                    b.take().ok_or(SCRATCH)?.write(&mut writer)?;
                    b = right.next()?;
                }
            }
        }
        Self::finish(writer, count)
    }
}

/// A depleted input sorts after every remaining record.
pub(super) fn compare(a: Option<&Record>, b: Option<&Record>) -> Option<Ordering> {
    match (a, b) {
        (None, None) => None,
        (Some(_), None) => Some(Ordering::Less),
        (None, Some(_)) => Some(Ordering::Greater),
        (Some(a), Some(b)) => Some(a.key().cmp(b.key())),
    }
}

#[derive(Default)]
pub(super) struct Sorter {
    chunk: Vec<Record>,
    bytes: usize,
    rows: u64,
    levels: Vec<Option<Run>>,
}

impl Sorter {
    pub(super) fn push(&mut self, record: Record, cancel: &Cancellation) -> Result<(), String> {
        self.rows += 1;
        if self.rows > MAX_ROWS {
            return Err("Compare at most 50 million rows per file".into());
        }
        let size = record.bytes.len() + std::mem::size_of::<Record>();
        if self.bytes + size > RUN_BYTES || self.chunk.len() >= 65_536 {
            self.spill(cancel)?;
        }
        self.bytes += size;
        self.chunk.push(record);
        Ok(())
    }

    fn spill(&mut self, cancel: &Cancellation) -> Result<(), String> {
        check(cancel)?;
        self.chunk.sort_unstable_by(|a, b| a.key().cmp(b.key()));
        if self
            .chunk
            .windows(2)
            .any(|rows| rows[0].key() == rows[1].key())
        {
            return Err(DUPLICATE.into());
        }
        let count = self.chunk.len() as u64;
        let mut file = Run::writer()?;
        for row in self.chunk.drain(..) {
            check(cancel)?;
            row.write(&mut file)?;
        }
        self.bytes = 0;
        let mut run = Run::finish(file, count)?;
        for slot in &mut self.levels {
            let Some(existing) = slot.take() else {
                *slot = Some(run);
                return Ok(());
            };
            run = existing.merge(run, cancel)?;
        }
        self.levels.push(Some(run));
        Ok(())
    }

    pub(super) fn finish(mut self, cancel: &Cancellation) -> Result<Run, String> {
        if !self.chunk.is_empty() || self.levels.is_empty() {
            self.spill(cancel)?;
        }
        let mut runs = self.levels.into_iter().flatten();
        let first = runs.next().ok_or(SCRATCH)?;
        runs.try_fold(first, |left, right| left.merge(right, cancel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merges_multiple_levels_and_rejects_duplicates_across_runs() {
        let cancel = Cancellation::default();
        for duplicate in [true, false] {
            let mut sorter = Sorter::default();
            for n in [7u32, 2, 9, 4, if duplicate { 2 } else { 5 }] {
                sorter
                    .push(
                        Record {
                            bytes: n.to_be_bytes().into(),
                            key_len: 4,
                        },
                        &cancel,
                    )
                    .unwrap();
                sorter.spill(&cancel).unwrap();
            }
            let result = sorter.finish(&cancel);
            if duplicate {
                assert!(matches!(result,Err(reason) if reason==DUPLICATE));
            } else {
                let mut run = result.unwrap();
                for n in [2u32, 4, 5, 7, 9] {
                    assert_eq!(run.next().unwrap().unwrap().key(), n.to_be_bytes());
                }
                assert!(run.next().unwrap().is_none());
            }
        }
    }
}
