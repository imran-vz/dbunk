//! A full-table pin is a detached, encrypted snapshot. No database handle,
//! source credential or user-selected file path survives the read.
use super::*;
use crate::backend::table_stream::{self, Sink};
use std::{future::Future, ops::RangeInclusive};

pub struct TablePin {
    columns: Vec<String>,
    rows: u64,
    pub(in crate::backend) typed: bool,
    spool: Mutex<Spool>,
    pub(in crate::backend) baseline: Option<dataset::Baseline>,
}

impl TablePin {
    /// Call on the same blocking worker used for complete table exports.
    pub fn capture<F: Future<Output = Result<(), String>>>(
        runtime: &Handle,
        cancel: &Cancellation,
        produce: impl FnOnce(Sink) -> F,
    ) -> Result<Self, String> {
        check(cancel)?;
        let (sink, mut input) = table_stream::channel(cancel.clone());
        let mut spool = Spool::new()?;
        let mut columns = Vec::new();
        let mut rows = 0;
        let mut typed = false;
        runtime.block_on(async {
            let drain = async {
                while let Some(batch) = input.recv().await {
                    check(cancel)?;
                    if columns.is_empty() {
                        columns = batch.columns;
                    } else if columns != batch.columns {
                        return Err("The table columns changed during the read".to_owned());
                    }
                    if batch.rows.is_empty() {
                        continue;
                    }
                    if rows > 0 && typed == batch.storage.is_empty() {
                        return Err(STORAGE.into());
                    }
                    typed = !batch.storage.is_empty();
                    spool.push(rows + 1, &batch.rows, &batch.storage)?;
                    rows += batch.rows.len() as u64;
                }
                Ok(())
            };
            let stopped = async {
                while !cancel.is_cancelled() {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            };
            tokio::select! {
                result=async{tokio::try_join!(produce(sink),drain)}=>result.map(|_|()),
                _=stopped=>Err("Table read cancelled".to_owned())
            }
        })?;
        check(cancel)?;
        if columns.is_empty() {
            return Err("No table metadata was received".into());
        }
        Ok(Self {
            columns,
            rows,
            typed,
            spool: Mutex::new(spool),
            baseline: None,
        })
    }

    /// Replay a detached snapshot on the blocking export worker. Release
    /// the spool lock before waiting for the writer on each batch.
    pub async fn replay(&self, sink: Sink) -> Result<(), String> {
        let mut writer = sink.start(self.columns.clone())?;
        let mut index = 0;
        let mut count = 0;
        loop {
            if writer.cancelled() {
                return Err("Export cancelled".into());
            }
            let rows = {
                let mut spool = self.spool.lock().map_err(|_| STORAGE)?;
                let Some(entry) = spool.entries.get(index) else {
                    break;
                };
                if entry.first != count + 1 {
                    return Err(STORAGE.into());
                }
                spool.read(index)?.0
            };
            for row in rows {
                writer.push(row).await?;
                count += 1;
            }
            index += 1;
        }
        if count != self.rows {
            return Err(STORAGE.into());
        }
        writer.finish().await
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    pub(in crate::backend) fn columns(&self) -> &[String] {
        &self.columns
    }

    pub(in crate::backend) fn visit(
        &self,
        range: Option<RangeInclusive<u64>>,
        cancel: &Cancellation,
        mut visit: impl FnMut(&[String], u64, Vec<Option<String>>) -> Result<(), String>,
    ) -> Result<u64, String> {
        self.visit_with_storage(range, cancel, |columns, n, row, _| visit(columns, n, row))
    }

    pub(in crate::backend) fn visit_with_storage(
        &self,
        range: Option<RangeInclusive<u64>>,
        cancel: &Cancellation,
        mut visit: impl FnMut(&[String], u64, Vec<Option<String>>, &str) -> Result<(), String>,
    ) -> Result<u64, String> {
        if range.as_ref().is_some_and(|r| *r.end() > self.rows) {
            return Err(format!(
                "The pinned table has {} rows. Choose a range within the table",
                self.rows
            ));
        }
        let mut index = 0;
        loop {
            check(cancel)?;
            let (first, (rows, storage)) = {
                let mut spool = self.spool.lock().map_err(|_| STORAGE)?;
                let Some(entry) = spool.entries.get(index) else {
                    break;
                };
                let first = entry.first;
                let end = first + entry.count as u64;
                if let Some(r) = &range {
                    if first > *r.end() {
                        break;
                    }
                    if end <= *r.start() {
                        index += 1;
                        continue;
                    }
                }
                (first, spool.read(index)?)
            };
            for (i, row) in rows.into_iter().enumerate() {
                check(cancel)?;
                let number = first + i as u64;
                if range.as_ref().is_none_or(|r| r.contains(&number)) {
                    let tags = if self.typed {
                        storage
                            .get(i * self.columns.len()..(i + 1) * self.columns.len())
                            .ok_or(STORAGE)?
                    } else {
                        ""
                    };
                    visit(&self.columns, number, row, tags)?;
                }
            }
            index += 1;
        }
        Ok(self.rows)
    }
}
