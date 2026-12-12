//! A changed-row pin retains a keyed fingerprint of each opposite row.
//! The temporary file contains no original values or reusable hashes.
use super::*;
use crate::backend::grid_changes::Replacements;
use ring::hmac;
use std::{collections::HashMap, io::SeekFrom, sync::Mutex};

const MISSING: &str = "Pin changed source or current rows in Export first";
const STALE: &str = "The selected rows no longer match the comparison. Refresh and compare again";
const STORAGE: &str = "Could not access the temporary comparison. Check available disk space";
const LIMIT: &str =
    "Select fewer rows. Review up to 1,000 rows, 100,000 cells and 1 MiB of replacements";

pub(in crate::backend) struct Baseline {
    keys: Vec<String>,
    secret: hmac::Key,
    tags: Mutex<File>,
}

pub(super) struct Recording {
    secret: hmac::Key,
    tags: BufWriter<File>,
}

fn fingerprint<'a>(
    secret: &hmac::Key,
    row: impl IntoIterator<Item = Option<&'a str>>,
) -> hmac::Tag {
    let mut context = hmac::Context::with_key(secret);
    for cell in row {
        if let Some(text) = cell {
            context.update(&(text.len() as u64).to_be_bytes());
            context.update(text.as_bytes());
        } else {
            context.update(&u64::MAX.to_be_bytes());
        }
    }
    context.sign()
}

impl Recording {
    pub(super) fn new() -> Result<Self, String> {
        Ok(Self {
            secret: hmac::Key::generate(hmac::HMAC_SHA256, &ring::rand::SystemRandom::new())
                .map_err(|_| STORAGE)?,
            tags: BufWriter::new(tempfile::tempfile().map_err(|_| STORAGE)?),
        })
    }
    pub(super) fn push(&mut self, opposite: &Record, order: &[usize]) -> Result<(), String> {
        let tag = fingerprint(&self.secret, opposite.cells(order)?);
        self.tags
            .write_all(tag.as_ref())
            .map_err(|_| STORAGE.into())
    }
    pub(super) fn finish(self, keys: &[String]) -> Result<Baseline, String> {
        Ok(Baseline {
            keys: keys.to_vec(),
            secret: self.secret,
            tags: Mutex::new(self.tags.into_inner().map_err(|_| STORAGE)?),
        })
    }
}

fn key(row: &[Option<String>], indexes: &[usize]) -> Result<Vec<String>, String> {
    indexes
        .iter()
        .map(|&i| {
            row.get(i)
                .and_then(Clone::clone)
                .ok_or_else(|| "Choose rows with complete, non-NULL comparison keys".to_owned())
        })
        .collect()
}

impl TablePin {
    pub fn comparison_keys(&self) -> Option<&[String]> {
        self.baseline.as_ref().map(|b| b.keys.as_slice())
    }

    /// Match a bounded grid selection on a blocking worker. Values come
    /// from the detached pin, while row identity stays with the live grid.
    pub fn matched_updates(
        &self,
        columns: &[String],
        selected: &[Vec<Option<String>>],
        cancel: &Cancellation,
    ) -> Result<Vec<Replacements>, String> {
        check(cancel)?;
        let baseline = self.baseline.as_ref().ok_or(MISSING)?;
        if selected.is_empty()
            || selected.len() > 1000
            || selected.len().saturating_mul(columns.len()) > 100_000
        {
            return Err(LIMIT.into());
        }
        if columns.len() != self.columns().len()
            || columns.iter().collect::<HashSet<_>>().len() != columns.len()
            || selected.iter().any(|row| row.len() != columns.len())
        {
            return Err("Load all columns of the compared table".into());
        }
        let projection = positions(columns, self.columns())?;
        let source_keys = positions(self.columns(), &baseline.keys)?;
        let target_keys = positions(columns, &baseline.keys)?;
        let mut wanted = HashMap::new();
        for (index, row) in selected.iter().enumerate() {
            if wanted.insert(key(row, &target_keys)?, index).is_some() {
                return Err("The selected rows repeat a comparison key".into());
            }
        }
        let mut output = vec![Replacements::new(); selected.len()];
        let mut budget = 1024 * 1024_usize;
        self.visit(None, cancel, |_, number, row| {
            let Some(index) = wanted.remove(&key(&row, &source_keys)?) else {
                return Ok(());
            };
            let original = &selected[index];
            let tag = fingerprint(
                &baseline.secret,
                projection.iter().map(|&i| original[i].as_deref()),
            );
            let mut expected = [0u8; 32];
            {
                let mut tags = baseline.tags.lock().map_err(|_| STORAGE)?;
                tags.seek(SeekFrom::Start((number - 1) * 32))
                    .map_err(|_| STORAGE)?;
                tags.read_exact(&mut expected).map_err(|_| STORAGE)?;
            }
            if tag.as_ref() != expected || row.len() != projection.len() {
                return Err(STALE.into());
            }
            for (&i, value) in projection.iter().zip(row) {
                if value != original[i] {
                    budget = budget
                        .checked_sub(64 + value.as_ref().map_or(0, String::len))
                        .ok_or(LIMIT)?;
                    output[index].push((i, value));
                }
            }
            if output[index].is_empty() {
                return Err(STALE.into());
            }
            Ok(())
        })?;
        if !wanted.is_empty() {
            return Err("Each checked row must be in the pinned changes".into());
        }
        Ok(output)
    }
}
