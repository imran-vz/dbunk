//! A review of the entire selected file. Read it once, validate every batch
//! using the actual database driver, and retain only an authenticated,
//! encrypted temporary spool. Never reopen a user path during apply.
mod pin;
use super::{Action, Approved, Change, Driver, Outcome};
use crate::backend::{dataset, delimited, result_files::Cancellation};
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
pub use pin::TablePin;
use rand::{rngs::OsRng, RngCore};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Mutex,
};
use tokio::{runtime::Handle, sync::watch};
use zeroize::Zeroizing;

type Rows = Vec<Vec<Option<String>>>;
const STALE: &str =
    "The table, session or reviewed statements changed. Reload and review the file again";
const STORAGE: &str =
    "Could not read or write the private import review. Check available disk space";
const CANCELLED: &str = "File import cancelled";
const MAX_BATCHES: usize = 100_000;
const SPOOL_LIMIT: u64 = 16 * 1024 * 1024 * 1024;
const CONSUMED: &str = "This import has already been applied or stopped";

struct Entry {
    offset: u64,
    length: usize,
    first: u64,
    count: usize,
}
struct Spool {
    file: File,
    cipher: Aes256Gcm,
    entries: Vec<Entry>,
    bytes: u64,
}
impl Spool {
    fn new() -> Result<Self, String> {
        let mut key = Zeroizing::new([0; 32]);
        OsRng.fill_bytes(&mut *key);
        Ok(Self {
            file: tempfile::tempfile().map_err(|_| STORAGE)?,
            cipher: Aes256Gcm::new((&*key).into()),
            entries: Vec::new(),
            bytes: 0,
        })
    }
    fn nonce(index: usize) -> Nonce<aes_gcm::aead::consts::U12> {
        let mut value = [0u8; 12];
        value[4..].copy_from_slice(&(index as u64).to_be_bytes());
        value.into()
    }
    // Auxiliary data is reviewed SQL for import batches or storage classes
    // for captured tables. Encrypt and authenticate it together with its rows.
    fn push(&mut self, first: u64, rows: &Rows, auxiliary: &str) -> Result<(), String> {
        if self.entries.len() >= MAX_BATCHES {
            return Err(
                "Select a smaller range. An import can contain up to 100,000 batches".into(),
            );
        }
        let input = Zeroizing::new(serde_json::to_vec(&(rows, auxiliary)).map_err(|_| STORAGE)?);
        let sealed = self
            .cipher
            .encrypt(&Self::nonce(self.entries.len()), input.as_slice())
            .map_err(|_| STORAGE)?;
        let length = sealed.len();
        if self.bytes + length as u64 > SPOOL_LIMIT {
            return Err("The private import review exceeds 16 GiB. Choose a smaller range".into());
        }
        self.file.write_all(&sealed).map_err(|_| STORAGE)?;
        self.entries.push(Entry {
            offset: self.bytes,
            length,
            first,
            count: rows.len(),
        });
        self.bytes += length as u64;
        Ok(())
    }
    fn read(&mut self, index: usize) -> Result<(Rows, String), String> {
        let item = self.entries.get(index).ok_or(STORAGE)?;
        self.file
            .seek(SeekFrom::Start(item.offset))
            .map_err(|_| STORAGE)?;
        let mut bytes = vec![0; item.length];
        self.file.read_exact(&mut bytes).map_err(|_| STORAGE)?;
        let clear = Zeroizing::new(
            self.cipher
                .decrypt(&Self::nonce(index), bytes.as_slice())
                .map_err(|_| STORAGE)?,
        );
        serde_json::from_slice(&clear).map_err(|_| STORAGE.into())
    }
}

struct Staged {
    driver: Driver,
    destination: Change,
    proof: Approved,
    spool: Spool,
}

/// Owned by the database worker while it holds the transaction. Read and
/// authenticate one page at a time without keeping the source file open.
pub(in crate::backend) struct Import {
    spool: Option<Spool>,
    processed: Option<watch::Sender<usize>>,
    rows_read: usize,
    destination: Change,
    index: usize,
    pub total: usize,
    cancel: Cancellation,
}

pub(in crate::backend) struct Batch {
    pub first: usize,
    pub change: Change,
    pub sql: String,
}

impl Import {
    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub async fn next(&mut self) -> Result<Option<Batch>, String> {
        check(&self.cancel)?;
        // next() is called only after the previous page succeeded. Those
        // rows are still uncommitted until the worker returns its receipt.
        if let Some(progress) = &self.processed {
            if self.rows_read > 0 {
                progress.send_replace(self.rows_read);
            }
        }
        let index = self.index;
        let mut spool = self.spool.take().ok_or(STORAGE)?;
        let Some(entry) = spool.entries.get(index) else {
            return Ok(None);
        };
        let first = entry.first as usize;
        let count = entry.count;
        let (original, read) = tokio::task::spawn_blocking(move || {
            let result = spool.read(index);
            (spool, result)
        })
        .await
        .map_err(|_| STORAGE)?;
        self.spool = Some(original);
        self.index += 1;
        self.rows_read += count;
        let (rows, sql) = read?;
        check(&self.cancel)?;
        if rows.len() != count {
            return Err(STORAGE.into());
        }
        let mut change = self.destination.clone();
        change.rows = rows;
        change.validate()?;
        Ok(Some(Batch { first, change, sql }))
    }
}

/// Only one worker can claim the review. Paging the SQL cannot mutate it.
pub struct FileImport {
    staged: Mutex<Option<Staged>>,
    rows: usize,
    batches: usize,
    atomic: bool,
    tds: bool,
}

pub struct ImportPage {
    pub sql: String,
    pub first: u64,
    pub last: u64,
}

fn check(cancel: &Cancellation) -> Result<(), String> {
    if cancel.is_cancelled() {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

enum Source<'a> {
    File(&'a Path, bool),
    Pin(&'a TablePin),
}

impl FileImport {
    /// Called on an owned blocking file worker, never on the UI or async executor.
    pub fn review(
        driver: Driver,
        namespace: String,
        table: String,
        path: &Path,
        tab: bool,
        selection: &str,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        Self::stage(
            driver,
            namespace,
            table,
            Source::File(path, tab),
            selection,
            cancel,
        )
    }

    pub fn review_pin(
        driver: Driver,
        namespace: String,
        table: String,
        pin: &TablePin,
        selection: &str,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        Self::stage(
            driver,
            namespace,
            table,
            Source::Pin(pin),
            selection,
            cancel,
        )
    }

    fn stage(
        driver: Driver,
        namespace: String,
        table: String,
        source: Source<'_>,
        selection: &str,
        cancel: &Cancellation,
    ) -> Result<Self, String> {
        let runtime = Handle::current();
        let mut destination = Change {
            namespace,
            table,
            columns: vec![],
            rows: vec![],
            action: Action::Insert,
        };
        let mut spool = Spool::new()?;
        let mut proof: Option<Approved> = None;
        let mut count = 0;
        let mut rows = Vec::new();
        let mut first = 0;
        let mut bytes = 0;
        let mut stage = |destination: &Change, first: u64, rows: Rows| -> Result<(), String> {
            check(cancel)?;
            let mut change = destination.clone();
            change.rows = rows.clone();
            let review = runtime
                .block_on(driver.review(change))
                .map_err(|e| format!("Batch starting at data row {first}. {e}"))?;
            if review.count() != rows.len()
                || proof.as_ref().is_some_and(|p| !p.same_schema(&review))
            {
                return Err(STALE.into());
            }
            check(cancel)?;
            spool.push(first, &rows, review.sql())?;
            count += rows.len();
            // SQLite rotates its page token on every review. Retain the
            // newest proof after checking all pages against the same shape.
            proof = Some(review);
            Ok(())
        };
        let range = delimited::record_range(selection, 50_000_000)?;
        let visit = |columns: &[String], number: u64, row: Vec<Option<String>>| {
            if destination.columns.is_empty() {
                destination.columns = columns.to_vec();
            }
            let size = row
                .iter()
                .map(|c| c.as_ref().map_or(0, String::len) + 1)
                .sum::<usize>();
            if !rows.is_empty()
                && (rows.len() >= 1000
                    || (rows.len() + 1) * columns.len() > 25_000
                    || bytes + size > 512 * 1024)
            {
                stage(&destination, first, std::mem::take(&mut rows))?;
                bytes = 0;
            }
            if rows.is_empty() {
                first = number;
            }
            bytes += size;
            rows.push(row);
            Ok(())
        };
        match source {
            Source::File(path, tab) => dataset::visit_import(path, tab, range, cancel, visit),
            Source::Pin(pin) => pin.visit(range, cancel, visit),
        }?;
        if !rows.is_empty() {
            stage(&destination, first, rows)?;
        }
        check(cancel)?;
        if !driver.current() {
            return Err(STALE.into());
        }
        let proof = proof.ok_or("Choose at least one data row")?;
        let batches = spool.entries.len();
        let tds = matches!(&driver, Driver::Remote(s, _) if s.engine() == crate::DatabaseEngine::SqlServer);
        let atomic = tds || matches!(driver, Driver::MySql(..) | Driver::SQLite(..));
        Ok(Self {
            staged: Mutex::new(Some(Staged {
                driver,
                destination,
                proof,
                spool,
            })),
            rows: count,
            batches,
            atomic,
            tds,
        })
    }

    pub fn atomic(&self) -> bool {
        self.atomic
    }
    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn batches(&self) -> usize {
        self.batches
    }
    pub fn page(&self, index: usize) -> Result<ImportPage, String> {
        let mut lock = self.staged.lock().map_err(|_| STORAGE)?;
        let spool = &mut lock.as_mut().ok_or(CONSUMED)?.spool;
        let (_, sql) = spool.read(index)?;
        let entry = &spool.entries[index];
        let sql = if self.tds && self.batches > 1 {
            crate::backend::remote::RowsReview::import_page(
                &sql,
                entry.count,
                index == 0,
                index + 1 == self.batches,
            )?
        } else {
            sql
        };
        Ok(ImportPage {
            sql,
            first: entry.first,
            last: entry.first + entry.count as u64 - 1,
        })
    }

    /// Check the complete generated SQL and schema again on the same live
    /// session. Each driver remains responsible for its own audit and policy.
    pub fn apply(&self, cancel: &Cancellation) -> Result<Outcome, String> {
        self.apply_with_progress(cancel, |_| {})
    }

    pub fn apply_with_progress(
        &self,
        cancel: &Cancellation,
        confirmed: impl FnMut(usize),
    ) -> Result<Outcome, String> {
        self.apply_inner(cancel, confirmed, None)
    }

    /// Report processed pages while the transaction is open. Only the
    /// returned outcome distinguishes committed rows from rolled-back rows.
    pub fn apply_monitored(
        &self,
        cancel: &Cancellation,
        progress: watch::Sender<usize>,
    ) -> Result<Outcome, String> {
        self.apply_inner(
            cancel,
            |rows| {
                progress.send_replace(rows);
            },
            Some(progress.clone()),
        )
    }

    fn apply_inner(
        &self,
        cancel: &Cancellation,
        mut confirmed: impl FnMut(usize),
        processed: Option<watch::Sender<usize>>,
    ) -> Result<Outcome, String> {
        let mut staged = self
            .staged
            .lock()
            .map_err(|_| STORAGE)?
            .take()
            .ok_or(CONSUMED)?;
        let runtime = Handle::current();
        let mut result = Outcome {
            applied: 0,
            total: self.rows,
            error: None,
            uncertain: false,
        };
        if self.atomic {
            let Staged {
                driver,
                mut proof,
                spool,
                destination,
            } = staged;
            if cancel.is_cancelled() || !driver.current() {
                result.error = Some(
                    if cancel.is_cancelled() {
                        CANCELLED
                    } else {
                        STALE
                    }
                    .into(),
                );
                return Ok(result);
            }
            let import = Box::new(Import {
                spool: Some(spool),
                processed,
                rows_read: 0,
                destination,
                total: self.rows,
                index: 0,
                cancel: cancel.clone(),
            });
            match &mut proof {
                Approved::Local(review) => review.import = Some(import),
                Approved::Remote(review) if self.rows > 1 => review.attach_import(import),
                Approved::Remote(_) => (),
            }
            match runtime.block_on(driver.apply(proof)) {
                Ok(outcome) => result = outcome,
                Err(message) => result.error = Some(message),
            }
            if result.applied > 0 {
                confirmed(result.applied);
            }
            return Ok(result);
        }
        for index in 0..self.batches {
            let entry = &staged.spool.entries[index];
            let (first, count) = (entry.first, entry.count);
            let mut step = || -> Result<Outcome, String> {
                check(cancel)?;
                let (rows, sql) = staged.spool.read(index)?;
                let mut change = staged.destination.clone();
                change.rows = rows;
                let review = runtime.block_on(staged.driver.review(change))?;
                if review.count() != count
                    || !review.same_schema(&staged.proof)
                    || review.sql() != sql
                {
                    return Err(STALE.into());
                }
                check(cancel)?;
                runtime.block_on(staged.driver.apply(review))
            };
            let error = match step() {
                Err(reason) => Some(reason),
                Ok(outcome) => {
                    result.applied += outcome.applied;
                    if outcome.applied != 0 {
                        confirmed(result.applied);
                    }
                    result.uncertain = outcome.uncertain;
                    if outcome.error.is_some() {
                        outcome.error
                    } else if outcome.applied != count || outcome.uncertain {
                        Some("Incomplete write confirmation".into())
                    } else if index + 1 < self.batches {
                        staged.driver.after_write().err()
                    } else {
                        None
                    }
                }
            };
            if let Some(message) = error {
                result.error = Some(format!(
                    "Batch {} starting at data row {first}. {message}",
                    index + 1
                ));
                break;
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spool_rejects_swapped_batches_even_if_identical_in_size() {
        let mut spool = Spool::new().unwrap();
        for n in [1, 2] {
            spool
                .push(n, &vec![vec![Some(n.to_string()), None]], "insert")
                .unwrap();
        }
        assert_eq!(spool.read(0).unwrap().0[0][1], None);
        spool.entries.swap(0, 1);
        assert!(spool.read(0).is_err());
    }
}
