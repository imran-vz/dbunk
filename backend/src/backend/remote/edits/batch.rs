//! Each statement spans one row or a conditional Cassandra batch. No editor splitting or
//! retries. Keep the socket for the whole sequence so another tab cannot
//! change the database or start a transaction halfway through.
use super::super::{Client, InFlight};
use super::*;
use crate::backend::grid_changes::Import;
use std::ops::Range;
use tokio::{
    sync::watch,
    time::{Duration, Instant},
};

pub use crate::backend::grid_changes::Action as RowsAction;

pub struct RowsChange {
    pub database: String,
    pub table: String,
    pub epoch: Uuid,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub action: RowsAction,
}

impl From<CellChange> for RowsChange {
    fn from(change: CellChange) -> Self {
        Self {
            database: change.database,
            table: change.table,
            epoch: change.epoch,
            columns: change.columns,
            rows: vec![change.row],
            action: RowsAction::Update {
                values: vec![(change.index, change.value)],
            },
        }
    }
}

pub struct RowsReview {
    /// Exact statements, separated for display only.
    pub sql: String,
    /// Rows already at the requested value do not generate statements.
    pub count: usize,
    pub(super) plan: Reviewed,
}

impl RowsReview {
    pub fn partition_batch(&self) -> bool {
        matches!(self.plan.statements.as_slice(), [item] if item.count > 1)
    }

    pub(in crate::backend) fn attach_import(&mut self, import: Box<Import>) {
        self.plan.import = Some(import);
    }

    // The encrypted spool holds individually reviewable pages. The file
    // worker submits a single BEGIN and COMMIT around all guarded statements.
    pub(in crate::backend) fn import_page(
        sql: &str,
        count: usize,
        first: bool,
        last: bool,
    ) -> Result<String, String> {
        let mut page = String::new();
        if first {
            page.push_str(BEGIN);
            page.push('\n');
        }
        if count == 1 {
            page.push_str(sql);
            page.push_str(ROW_GUARD);
        } else {
            page.push_str(
                sql.strip_prefix(BEGIN)
                    .and_then(|s| s.strip_prefix('\n'))
                    .and_then(|s| s.strip_suffix(COMMIT))
                    .and_then(|s| s.strip_suffix('\n'))
                    .ok_or(STALE)?,
            );
        }
        if last {
            page.push('\n');
            page.push_str(COMMIT);
        }
        Ok(page)
    }

    pub(in crate::backend) fn same_shape(&self, other: &Self) -> bool {
        self.plan.shape == other.plan.shape
            && self.plan.database == other.plan.database
            && self.plan.table == other.plan.table
    }
}

pub(super) struct Reviewed {
    import: Option<Box<Import>>,
    token: Review,
    table: String,
    database: String,
    shape: Shape,
    statements: Vec<Statement>,
    command: &'static str,
}

pub(super) struct Statement {
    /// One-based input row (some unchanged rows may have been skipped).
    pub(super) row: usize,
    pub(super) count: usize,
    pub(super) span: Range<usize>,
}

/// SQL Server counts multi-row changes only after commit. Cassandra
/// retains its confirmed prefix. A lost reply is never a safe retry.
#[derive(Debug, PartialEq, Eq)]
pub struct RowsOutcome {
    pub applied: usize,
    pub total: usize,
    pub error: Option<String>,
    pub uncertain: bool,
}

impl RowsOutcome {
    fn new(total: usize) -> Self {
        Self {
            applied: 0,
            total,
            error: None,
            uncertain: false,
        }
    }

    fn stop(&mut self, row: usize, reason: &str, uncertain: bool) {
        self.error = Some(format!("Row {row}: {reason}"));
        self.uncertain = uncertain;
    }

    fn record(&mut self, row: usize, count: usize, result: Option<bool>) -> bool {
        match result {
            Some(true) => self.applied += count,
            Some(false) if count > 1 => {
                self.error = Some(format!(
                    "Partition conflict. None of the {count} rows were written"
                ))
            }
            Some(false) => self.stop(row, CONFLICT, false),
            None => self.stop(row, UNCERTAIN, true),
        }
        self.error.is_none()
    }
}

fn command(engine: DatabaseEngine, action: &RowsAction) -> &'static str {
    match (engine, action) {
        (DatabaseEngine::SqlServer, RowsAction::Update { .. } | RowsAction::UpdateEach { .. }) => {
            "sql_server_cell_edit"
        }
        (DatabaseEngine::SqlServer, RowsAction::Insert) => "sql_server_insert_rows",
        (DatabaseEngine::SqlServer, RowsAction::Delete) => "sql_server_delete_rows",
        (_, RowsAction::Update { .. } | RowsAction::UpdateEach { .. }) => "cassandra_cell_edit",
        (_, RowsAction::Insert) => "cassandra_insert_rows",
        (_, RowsAction::Delete) => "cassandra_delete_rows",
    }
}

// Never take ownership of a transaction started by the user. Acknowledged
// boundaries keep driver errors and cancellation from leaking an open
// transaction into the next operation on the shared server connection.
const BEGIN: &str =
    "IF @@TRANCOUNT <> 0 OR (@@OPTIONS & 2) <> 0 THROW 50001, 'Finish your transaction first', 1;
BEGIN TRANSACTION;
SELECT 1 AS [dbunk_applied];";
const COMMIT: &str =
    "IF @@TRANCOUNT <> 1 OR XACT_STATE() <> 1 THROW 50002, 'Unexpected transaction state', 1;
COMMIT TRANSACTION;
SELECT 1 AS [dbunk_applied];";
const ROLLBACK: &str = "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION;
SELECT 1 AS [dbunk_applied];";
const ROW_GUARD: &str = "
IF @@ROWCOUNT <> 1 THROW 50003, 'Expected one matching row', 1;";

fn transaction(sql: String, statements: &mut [Statement], insert: bool) -> Result<String, String> {
    let limit = if insert {
        crate::backend::grid_changes::IMPORT_SQL_BYTES
    } else {
        MAX_SQL
    };
    let mut wrapped = format!("{BEGIN}\n");
    for statement in statements {
        let start = wrapped.len();
        wrapped.push_str(&sql[statement.span.clone()]);
        wrapped.push_str(ROW_GUARD);
        if wrapped.len() - start > MAX_SQL || wrapped.len() + 1 + COMMIT.len() > limit {
            return Err("The transaction exceeds the review limit. Choose fewer rows".into());
        }
        statement.span = start..wrapped.len();
        wrapped.push('\n');
    }
    wrapped.push_str(COMMIT);
    Ok(wrapped)
}

// Conditional CQL batches are atomic only within one partition. Compare
// each component independently. Different spellings can miss batching but
// must never cause two different partition keys to be grouped together.
pub(super) fn group_partition(
    shape: &Shape,
    change: &RowsChange,
    sql: &mut String,
    statements: &mut Vec<Statement>,
) {
    if !(2..=128).contains(&statements.len()) || sql.len() > 32 * 1024 {
        return;
    }
    let mut components = 0;
    for (name, column) in &shape.columns {
        if !matches!(column.key, Some((0, _))) {
            continue;
        }
        let Some(index) = change.columns.iter().position(|s| s == name) else {
            return;
        };
        let first = &change.rows[statements[0].row - 1][index];
        if first.is_none()
            || statements
                .iter()
                .any(|s| change.rows[s.row - 1][index] != *first)
        {
            return;
        }
        components += 1;
    }
    if components == 0 {
        return;
    }
    *sql = format!("BEGIN BATCH\n{sql}\nAPPLY BATCH;");
    let count = statements.len();
    statements.truncate(1);
    statements[0].count = count;
    statements[0].span = 0..sql.len();
}

async fn next_page(
    stream: &mut Import,
    shape: &Shape,
    epoch: Uuid,
) -> Result<Option<(String, Vec<Statement>)>, String> {
    let Some(batch) = stream.next().await? else {
        return Ok(None);
    };
    let change = RowsChange {
        epoch,
        database: batch.change.namespace,
        table: batch.change.table,
        columns: batch.change.columns,
        rows: batch.change.rows,
        action: RowsAction::Insert,
    };
    let (mut sql, mut statements) = plan::render(DatabaseEngine::SqlServer, shape, &change)?;
    if statements.len() != change.rows.len() {
        return Err(STALE.into());
    }
    if statements.len() > 1 {
        sql = transaction(sql, &mut statements, true)?;
    }
    if sql != batch.sql {
        return Err(STALE.into());
    }
    if statements.len() == 1 {
        sql.push_str(ROW_GUARD);
        statements[0].span.end = sql.len();
    }
    for statement in &mut statements {
        statement.row += batch.first - 1;
    }
    Ok(Some((sql, statements)))
}

async fn boundary(client: &mut Client, sql: &str, deadline: Instant, limits: Limits) -> bool {
    matches!(tokio::time::timeout_at(deadline,client.run(sql,limits,Request::Query)).await,
        Ok(Ok(rows)) if applied(DatabaseEngine::SqlServer,&rows)==Some(true))
}

impl RemoteSession {
    pub async fn review_rows(&self, change: RowsChange) -> Result<RowsReview, String> {
        if let Err(SafetyRefusal::Blocked { reason, .. }) =
            assert_permitted(&self.0.policy, &WriteIntent::RowMutation, false)
        {
            return Err(reason.into());
        }
        if self.data_epoch() != Some(change.epoch) {
            return Err(STALE.into());
        }
        plan::validate_bounds(&change)?;
        let shape = self
            .edit_shape(&change.database, &change.table, &Uuid::new_v4().to_string())
            .await?;
        let (mut sql, mut statements) = plan::render(self.engine(), &shape, &change)?;
        let count = statements.len();
        if self.engine() == DatabaseEngine::Cassandra {
            group_partition(&shape, &change, &mut sql, &mut statements);
        }
        if self.engine() == DatabaseEngine::SqlServer && statements.len() > 1 {
            sql = transaction(
                sql,
                &mut statements,
                matches!(change.action, RowsAction::Insert),
            )?;
        }
        let generation = self
            .data_epoch()
            .filter(|epoch| *epoch == change.epoch)
            .ok_or(STALE)?;
        Ok(RowsReview {
            count,
            plan: Reviewed {
                import: None,
                token: Review::new(generation, &sql),
                database: change.database,
                table: change.table,
                shape,
                statements,
                command: command(self.engine(), &change.action),
            },
            sql,
        })
    }

    pub async fn apply_rows(&self, review: RowsReview, id: &str) -> Result<RowsOutcome, String> {
        let RowsReview {
            sql,
            count,
            mut plan,
        } = review;
        // Bulk import through the grid has the stronger reviewed row policy.
        let intent = WriteIntent::RowMutation;
        let auth = assert_permitted(&self.0.policy, &intent, true)
            .map_err(|_| "This connection does not allow row changes")?;
        if sql.len() > crate::backend::grid_changes::IMPORT_SQL_BYTES
            || count != plan.statements.iter().map(|s| s.count).sum::<usize>()
            || plan.token != Review::new(self.data_epoch().ok_or(STALE)?, &sql)
            || self.edit_shape(&plan.database, &plan.table, id).await? != plan.shape
        {
            return Err(STALE.into());
        }
        let mut import = plan.import.take();
        if import.is_some()
            && (self.engine() != DatabaseEngine::SqlServer
                || plan.command != "sql_server_insert_rows")
        {
            return Err(STALE.into());
        }
        let count = import.as_ref().map_or(count, |stream| stream.total);
        let mut closed = self.0.closed.subscribe();
        let deadline = self.0.command_deadline();
        let mut slot = self.0.acquire(deadline).await?;
        let socket = slot.as_mut().ok_or(STALE)?;
        if *closed.borrow() || socket.generation != plan.token.generation {
            return Err(STALE.into());
        }
        socket.generation = Uuid::new_v4();
        let socket = slot.take();
        // Dropping the task between packets retires this socket and its route.
        let mut flight = InFlight {
            session: &self.0,
            socket,
            slot,
        };
        let (signal, mut stop) = watch::channel(false);
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.into(), signal));

        let mut outcome = RowsOutcome::new(count);
        let deadline = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(300));
        let limits = Limits {
            max_rows: 2,
            max_bytes: 512 * 1024,
        };
        let atomic = self.engine() == DatabaseEngine::SqlServer && count > 1;
        if atomic {
            let client = &mut flight.socket.as_mut().expect("request owns socket").client;
            let began = tokio::select! {
                biased;
                _=closed.changed()=>false,
                _=stop.changed()=>false,
                result=boundary(client,BEGIN,deadline,limits)=>result,
            };
            if !began {
                outcome.error = Some(
                    "Could not start the review transaction. Reconnect and review again".into(),
                );
                return Ok(outcome);
            }
        }
        let mut single = Some((sql, plan.statements));
        'pages: loop {
            let (sql, statements) = if let Some(stream) = &mut import {
                match next_page(stream, &plan.shape, plan.token.generation).await {
                    Ok(Some(page)) => page,
                    Ok(None) => break,
                    Err(reason) => {
                        outcome.error = Some(reason);
                        break;
                    }
                }
            } else if let Some(page) = single.take() {
                page
            } else {
                break;
            };
            for statement in statements {
                let row = statement.row;
                if *closed.borrow()
                    || *stop.borrow()
                    || Instant::now() >= deadline
                    || import.as_ref().is_some_and(|s| s.cancelled())
                {
                    outcome.stop(row, "Stopped before sending this row", false);
                    break 'pages;
                }
                let client = &mut flight.socket.as_mut().expect("request owns socket").client;
                let source = &sql[statement.span];
                let response = tokio::select! {
                    biased;
                    _ = closed.changed() => None,
                    _ = stop.changed() => None,
                    _ = tokio::time::sleep_until(deadline) => None,
                    result = client.run(source, limits, Request::Query) => Some(result),
                };
                let acknowledgement = match response {
                    Some(Ok(rows)) => applied(self.engine(), &rows),
                    Some(Err(message)) => {
                        // TDS keeps a socket only for a fully consumed, nonfatal
                        // server error. Cassandra LWT timeouts are always ambiguous.
                        if matches!(client, Client::SqlServer(c) if !c.is_closed()) {
                            outcome.stop(row, &message, false);
                        } else {
                            outcome.stop(row, &format!("{message}. {UNCERTAIN}"), true);
                        }
                        break 'pages;
                    }
                    None => None,
                };
                if !outcome.record(row, statement.count, acknowledgement) {
                    break 'pages;
                }
                if !atomic
                    && outcome.applied == statement.count
                    && auth.audit_disposition() == AuditDisposition::RequiredAfterSuccess
                {
                    gate::record_override(&self.0.pool, &self.0.id, plan.command, &intent).await;
                }
            }
        }
        if outcome.error.is_none() && outcome.applied != count {
            outcome.error = Some("Incomplete import".into());
        }
        if atomic {
            // No row is confirmed yet. On cancellation mid-packet the
            // socket must be discarded; do not issue more statements on it.
            outcome.applied = 0;
            let client = &mut flight.socket.as_mut().expect("request owns socket").client;
            if outcome.error.is_some()
                || import.as_ref().is_some_and(|s| s.cancelled())
                || *closed.borrow()
                || *stop.borrow()
                || Instant::now() >= deadline
            {
                if outcome.uncertain
                    || !boundary(
                        client,
                        ROLLBACK,
                        Instant::now() + Duration::from_secs(5),
                        limits,
                    )
                    .await
                {
                    outcome.uncertain = true;
                    outcome.error = Some(
                        "Rollback was not acknowledged. Check the table before retrying".into(),
                    );
                    return Ok(outcome);
                }
                let reason = outcome.error.as_deref().unwrap_or("Stopped before commit");
                outcome.error = Some(format!("{reason}. Transaction rolled back"));
            } else {
                // Once sent, wait for the commit receipt even if Stop is pressed.
                if !boundary(client, COMMIT, deadline, limits).await {
                    outcome.error = Some(UNCERTAIN.into());
                    outcome.uncertain = true;
                    return Ok(outcome);
                }
                outcome.applied = count;
                if auth.audit_disposition() == AuditDisposition::RequiredAfterSuccess {
                    gate::record_override(&self.0.pool, &self.0.id, plan.command, &intent).await;
                }
            }
        }
        if !outcome.uncertain && !self.is_closed() {
            *flight.slot = flight.socket.take();
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_or_lost_acknowledgement_stops_at_the_verified_prefix() {
        for (reply, uncertain) in [(Some(false), false), (None, true)] {
            let mut result = RowsOutcome::new(3);
            assert!(result.record(1, 1, Some(true)));
            assert!(!result.record(4, 1, reply));
            assert_eq!(result.applied, 1);
            assert_eq!(result.total, 3);
            assert_eq!(result.uncertain, uncertain);
            assert!(result.error.unwrap().starts_with("Row 4:"));
        }
    }
}
