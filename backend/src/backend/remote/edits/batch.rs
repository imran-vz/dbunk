//! A review contains one statement per row. No editor batch splitting or
//! retries. Keep the socket for the whole sequence so another tab cannot
//! change the database or start a transaction halfway through.
use super::super::{Client, InFlight};
use super::*;
use std::ops::Range;
use tokio::{
    sync::watch,
    time::{Duration, Instant},
};

pub enum RowsAction {
    /// Each (column index, new value) is applied to every selected row.
    Update {
        values: Vec<(usize, Option<String>)>,
    },
    /// The named columns are the insert projection. Omit generated columns.
    Insert,
    Delete,
}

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
    pub(in crate::backend) fn same_shape(&self, other: &Self) -> bool {
        self.plan.shape == other.plan.shape
            && self.plan.database == other.plan.database
            && self.plan.table == other.plan.table
    }
}

pub(super) struct Reviewed {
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

    fn record(&mut self, row: usize, result: Option<bool>) -> bool {
        match result {
            Some(true) => self.applied += 1,
            Some(false) => self.stop(row, CONFLICT, false),
            None => self.stop(row, UNCERTAIN, true),
        }
        self.error.is_none()
    }
}

fn command(engine: DatabaseEngine, action: &RowsAction) -> &'static str {
    match (engine, action) {
        (DatabaseEngine::SqlServer, RowsAction::Update { .. }) => "sql_server_cell_edit",
        (DatabaseEngine::SqlServer, RowsAction::Insert) => "sql_server_insert_rows",
        (DatabaseEngine::SqlServer, RowsAction::Delete) => "sql_server_delete_rows",
        (_, RowsAction::Update { .. }) => "cassandra_cell_edit",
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
            count: statements.len(),
            plan: Reviewed {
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
        let RowsReview { sql, count, plan } = review;
        // Bulk import through the grid has the stronger reviewed row policy.
        let intent = WriteIntent::RowMutation;
        let auth = assert_permitted(&self.0.policy, &intent, true)
            .map_err(|_| "This connection does not allow row changes")?;
        if sql.len() > crate::backend::grid_changes::IMPORT_SQL_BYTES
            || count != plan.statements.len()
            || plan.token != Review::new(self.data_epoch().ok_or(STALE)?, &sql)
            || self.edit_shape(&plan.database, &plan.table, id).await? != plan.shape
        {
            return Err(STALE.into());
        }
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
        for statement in plan.statements {
            let row = statement.row;
            if *closed.borrow() || *stop.borrow() || Instant::now() >= deadline {
                outcome.stop(row, "Stopped before sending this row", false);
                break;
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
                    break;
                }
                None => None,
            };
            if !outcome.record(row, acknowledgement) {
                break;
            }
            if !atomic
                && outcome.applied == 1
                && auth.audit_disposition() == AuditDisposition::RequiredAfterSuccess
            {
                gate::record_override(&self.0.pool, &self.0.id, plan.command, &intent).await;
            }
        }
        if atomic {
            // No row is confirmed yet. On cancellation mid-packet the
            // socket must be discarded; do not issue more statements on it.
            outcome.applied = 0;
            let client = &mut flight.socket.as_mut().expect("request owns socket").client;
            if outcome.error.is_some()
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
            assert!(result.record(1, Some(true)));
            assert!(!result.record(4, reply));
            assert_eq!(result.applied, 1);
            assert_eq!(result.total, 3);
            assert_eq!(result.uncertain, uncertain);
            assert!(result.error.unwrap().starts_with("Row 4:"));
        }
    }
}
