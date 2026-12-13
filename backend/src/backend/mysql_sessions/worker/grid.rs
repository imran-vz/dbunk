//! All preview checks and the reviewed changes run on this worker's own
//! socket. A cancelled or abandoned transaction never returns to the queue.
mod catalog;
mod plan;
mod values;

use super::{Failure, MySqlResult, MySqlSessionError, Reply, Request, Worker};
use crate::backend::grid_changes::{Action, Change, Outcome, Review};
use crate::safety::policy::{assert_permitted, AuditDisposition, SafetyRefusal, WriteIntent};
use sha2::{Digest, Sha256};
use sqlx::Executor;
use std::collections::{BTreeMap, HashSet, VecDeque};
use tokio::sync::watch;
use uuid::Uuid;

const STALE: &str = "The page, table or MySQL session changed. Reload and review the edit again";
const CONFLICT: &str = "An original row changed or disappeared. Reload the table";

fn refuse(reason: impl Into<String>) -> Failure {
    Failure::Request(MySqlSessionError::Database(reason.into()))
}

/// Called after the plan has checked the projection and cell indices. Group
/// work by destination charset, even when the session itself uses UTF-8.
fn repertoires<'a>(
    shape: &'a catalog::Shape,
    change: &Change,
) -> Result<BTreeMap<&'a str, super::encoding::Repertoire>, Failure> {
    let mut sets = BTreeMap::<&str, super::encoding::Repertoire>::new();
    for (index, name) in change.columns.iter().enumerate() {
        let column = shape.columns.get(name).ok_or_else(|| refuse(STALE))?;
        if !crate::dispatch::transport::mysql_legacy_charset(&column.charset) {
            continue;
        }
        let set = sets.entry(&column.charset).or_default();
        for text in change.rows.iter().filter_map(|row| row[index].as_deref()) {
            set.include(text, &column.charset)?;
        }
    }
    for values in change.action.updates() {
        for (index, value) in values {
            let column = shape
                .columns
                .get(&change.columns[*index])
                .ok_or_else(|| refuse(STALE))?;
            if let (Some(set), Some(text)) = (sets.get_mut(column.charset.as_str()), value) {
                set.include(text, &column.charset)?;
            }
        }
    }
    Ok(sets)
}

fn fingerprint(row: &[Option<String>]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for cell in row {
        match cell {
            None => hash.update(u64::MAX.to_le_bytes()),
            Some(value) => {
                hash.update((value.len() as u64).to_le_bytes());
                hash.update(value.as_bytes());
            }
        }
    }
    hash.finalize().into()
}

struct Page {
    namespace: String,
    table: String,
    columns: Vec<String>,
    rows: HashSet<[u8; 32]>,
}

#[derive(Default)]
pub(super) struct Pages(VecDeque<Page>);

impl Pages {
    pub(super) fn remember(&mut self, namespace: &str, table: &str, page: &MySqlResult) {
        self.0
            .retain(|p| p.namespace != namespace || p.table != table);
        if page.truncated || page.truncated_cells != 0 || page.columns.len() > 4096 {
            return;
        }
        self.0.truncate(7);
        self.0.push_front(Page {
            namespace: namespace.into(),
            table: table.into(),
            columns: page.columns.clone(),
            rows: page.rows.iter().map(|row| fingerprint(row)).collect(),
        });
    }

    fn accepts(&self, change: &Change) -> bool {
        matches!(change.action, Action::Insert)
            || self.0.iter().any(|page| {
                page.namespace == change.namespace
                    && page.table == change.table
                    && page.columns == change.columns
                    && change
                        .rows
                        .iter()
                        .all(|row| page.rows.contains(&fingerprint(row)))
            })
    }
}

impl Worker {
    pub(super) fn advance_epoch(&mut self) {
        self.epoch.send_replace(Uuid::new_v4());
        self.pages.0.clear();
    }

    pub(super) async fn grid(
        &mut self,
        request: Request,
        mut stopped: watch::Receiver<bool>,
        retired: &mut watch::Receiver<bool>,
    ) -> Result<Reply, Failure> {
        let apply = matches!(&request, Request::GridApply(_));
        let limit = if apply {
            std::time::Duration::from_secs(300)
        } else {
            super::METADATA_TIMEOUT
        };
        // No KILL QUERY can land between two DML statements or hit the next
        // request. Dropping a packet mid-flight also drops its whole session.
        tokio::select! {
            biased;
            _ = retired.wait_for(|v| *v) => Err(Failure::Fatal("MySQL session retired during a grid operation".into())),
            _ = stopped.wait_for(|v| *v) => Err(Failure::Fatal("Grid operation stopped and MySQL session closed".into())),
            _ = tokio::time::sleep(limit) => Err(Failure::Fatal("MySQL grid operation timed out".into())),
            result = self.transact(request, apply) => result,
        }
    }

    async fn transact(&mut self, request: Request, apply: bool) -> Result<Reply, Failure> {
        let policy = crate::safety::gate::resolved_policy(&self.resolved);
        let intent = WriteIntent::RowMutation;
        let audit = match assert_permitted(&policy, &intent, apply) {
            Ok(auth) => auth.audit_disposition(),
            Err(SafetyRefusal::Blocked { reason, .. }) => return Err(refuse(reason)),
            Err(SafetyRefusal::NeedsConfirmation { .. }) if !apply => AuditDisposition::NotRequired,
            Err(_) => return Err(refuse("Review these changes before applying them")),
        };
        let epoch = *self.epoch.borrow();
        match &request {
            Request::GridReview(expected, change)
                if *expected == epoch && self.pages.accepts(change) => {}
            Request::GridApply(review)
                if review.matches(epoch) && self.pages.accepts(review.change()) =>
            {
                self.advance_epoch()
            }
            _ => return Err(refuse(STALE)),
        }

        let session = catalog::begin(&mut self.connection).await?;
        let result = self.pending(request, epoch, &session).await;
        let commit = matches!(&result, Ok(Reply::GridApply(outcome)) if outcome.error.is_none());
        if matches!(result, Err(Failure::Fatal(_))) {
            return result;
        }
        // Record the accepted override immediately before COMMIT, since the
        // response to COMMIT itself can be lost.
        if commit && audit == AuditDisposition::RequiredAfterSuccess {
            crate::safety::gate::record_override(
                &self.state.pool,
                &self.connection_id,
                "mysql_grid_edit",
                &intent,
            )
            .await;
        }
        let end = if commit {
            "COMMIT AND NO CHAIN NO RELEASE"
        } else {
            "ROLLBACK AND NO CHAIN NO RELEASE"
        };
        let receipt = self.connection.execute(end).await.map_err(|_| {
            Failure::Fatal("MySQL could not confirm the end of the grid transaction".into())
        })?;
        // A trigger can touch a nontransactional table even when the
        // selected table is InnoDB. Do not claim a clean rollback then.
        // MariaDB can retain the preceding statement's diagnostics in
        // @@warning_count. Only the ROLLBACK receipt belongs to this command.
        if !commit && apply && receipt.warnings() != 0 {
            return Err(Failure::Fatal("MySQL reported a rollback warning".into()));
        }
        result
    }

    async fn pending(
        &mut self,
        request: Request,
        epoch: Uuid,
        session: &catalog::Settings,
    ) -> Result<Reply, Failure> {
        let change = match &request {
            Request::GridReview(_, change) => change.as_ref(),
            Request::GridApply(review) => review.change(),
            _ => unreachable!("grid request"),
        };
        let shape = catalog::capture(&mut self.connection, change, session).await?;
        if let Request::GridReview(_, change) = request {
            let plan = self.checked_plan(&shape, &change).await?;
            let review =
                Review::new(epoch, *change, shape.schema, plan.statements).map_err(refuse)?;
            return Ok(Reply::GridReview(Box::new(review)));
        }
        let Request::GridApply(mut review) = request else {
            unreachable!("grid request")
        };
        if review.schema() != shape.schema {
            return Err(refuse(STALE));
        }
        let total = review.count();
        let mut import = review.import.take();
        let mut completed = 0;
        // The transaction owns a metadata lock on the target. Rebuild each
        // page against that shape before sending any of its statements.
        let result: Result<(), Failure> = async {
            loop {
                let batch = if let Some(stream) = &mut import {
                    let Some(batch) = stream.next().await.map_err(refuse)? else {
                        break;
                    };
                    Some(batch)
                } else {
                    None
                };
                let (change, sql) = batch.as_ref().map_or((review.change(), review.sql()), |b| {
                    (&b.change, b.sql.as_str())
                });
                let plan = self.checked_plan(&shape, change).await?;
                if plan.statements.join("\n") != sql {
                    return Err(refuse(STALE));
                }
                for (index, statement) in plan.statements.iter().enumerate() {
                    if import.as_ref().is_some_and(|i| i.cancelled()) {
                        return Err(refuse("Import cancelled"));
                    }
                    self.write_statement(
                        statement,
                        plan.checks[index].as_deref(),
                        plan.counts[index],
                    )
                    .await?;
                    completed += plan.counts[index];
                }
                if import.is_none() {
                    break;
                }
            }
            if completed != total {
                return Err(refuse(STALE));
            }
            Ok(())
        }
        .await;
        let error = match result {
            Ok(()) => None,
            Err(Failure::Request(error)) => Some(format!(
                "After {completed} rows. MySQL rolled back the grid transaction. {error}"
            )),
            Err(fatal) => return Err(fatal),
        };
        Ok(Reply::GridApply(Outcome {
            applied: if error.is_none() { total } else { 0 },
            total,
            error,
            uncertain: false,
        }))
    }

    async fn checked_plan(
        &mut self,
        shape: &catalog::Shape,
        change: &Change,
    ) -> Result<plan::Plan, Failure> {
        let plan = plan::build(change, shape).map_err(refuse)?;
        for (charset, characters) in repertoires(shape, change)? {
            characters.verify(&mut self.connection, charset).await?;
        }
        Ok(plan)
    }

    async fn write_statement(
        &mut self,
        sql: &str,
        check: Option<&str>,
        expected: usize,
    ) -> Result<(), Failure> {
        let result = self
            .connection
            .execute(sql)
            .await
            .map_err(Failure::from_sqlx)?;
        if result.rows_affected() != expected as u64 {
            return Err(refuse(CONFLICT));
        }
        // A successful non-strict write can still coerce or truncate a value.
        if result.warnings() != 0 {
            return Err(refuse(
                "MySQL returned a warning. Check the column types and limits",
            ));
        }
        if let Some(check) = check {
            if self
                .connection
                .fetch_optional(check)
                .await
                .map_err(Failure::from_sqlx)?
                .is_none()
            {
                return Err(refuse(
                    "The stored values did not match the reviewed update",
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
