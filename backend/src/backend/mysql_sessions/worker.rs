//! The session worker: owns the connection and its SSH route, runs one
//! request at a time and closes for good on failure or retirement.
mod encoding;
mod export;
mod grid;

use std::sync::Arc;
use std::time::Instant;

use futures_util::TryStreamExt;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlDatabaseError, MySqlRow};
use sqlx::{Column, ConnectOptions, Connection, Either, Executor, Row};
use tokio::sync::{mpsc, watch, Mutex};

use super::rows::Collector;
use super::{
    CancelState, Envelope, MySqlCancel, MySqlColumn, MySqlConstraint, MySqlForeignKey, MySqlIndex,
    MySqlObjectKind, MySqlObjects, MySqlResult, MySqlRoutine, MySqlRoutineKind, MySqlServerInfo,
    MySqlSessionError, MySqlSessionStatus, MySqlStructure, MySqlTrigger, Reply, Request, Shared,
    Target, Tracker, KILL_TIMEOUT, METADATA_KILL_GRACE, METADATA_TIMEOUT, MYSQL_MAX_CATALOG_ITEMS,
    QUEUE,
};
use crate::app::AppState;
use crate::backend::bastions::ProbeRoute;
use crate::backend::Inner;
use crate::safety::policy::{assert_permitted, AuditDisposition, SafetyRefusal, WriteIntent};
use crate::schema_edit::SessionApply;
use crate::{quote_backtick, StoredConnection};

pub(super) struct Session {
    connection: MySqlConnection,
    legacy: Option<encoding::Legacy>,
    thread: u64,
    server: MySqlServerInfo,
}

pub(super) struct Opened {
    pub connection_id: String,
    pub resolved: StoredConnection,
    pub route: ProbeRoute,
    pub bridge: Option<super::bridge::Bridge>,
    pub options: MySqlConnectOptions,
    pub session: Session,
}

pub(super) async fn configure(
    connection: &mut MySqlConnection,
    settings: &crate::AdapterOptions,
    read_only: bool,
) -> Result<Option<encoding::Legacy>, String> {
    for sql in crate::backend::session_settings::mysql(settings)? {
        connection
            .execute(sql.as_str())
            .await
            .map_err(|e| message(&e))?;
    }
    if let Some(ms) = settings.mysql_statement_timeout_ms {
        // MariaDB uses fractional seconds. MySQL limits read-only SELECTs
        // in whole milliseconds. Do not substitute one variable on failure.
        let version = connection
            .fetch_one("SELECT VERSION()")
            .await
            .map_err(|e| message(&e))?;
        let version = text_at(&version, 0).ok_or("Could not identify MySQL server")?;
        let command = if version.to_ascii_lowercase().contains("mariadb") {
            format!(
                "SET SESSION max_statement_time = {}.{:03}",
                ms / 1000,
                ms % 1000
            )
        } else {
            format!("SET SESSION max_execution_time = {ms}")
        };
        connection
            .execute(command.as_str())
            .await
            .map_err(|e| message(&e))?;
    }
    if read_only {
        connection
            .execute("SET SESSION TRANSACTION READ ONLY")
            .await
            .map_err(|e| message(&e))?;
    }
    encoding::Legacy::configure(connection, settings).await
}

/// Apply session policy only on the same authenticated connection that
/// passed host selection. A failed setup cannot trigger another login.
pub(super) async fn start_session(
    mut connection: MySqlConnection,
    settings: &crate::AdapterOptions,
    read_only: bool,
) -> Result<Session, MySqlSessionError> {
    let legacy = configure(&mut connection, settings, read_only)
        .await
        .map_err(MySqlSessionError::Unavailable)?;
    let setup = async {
        let row = connection
            .fetch_one("SELECT CONNECTION_ID(), VERSION(), DATABASE()")
            .await?;
        Ok::<_, sqlx::Error>(row)
    };
    let row = match setup.await {
        Ok(row) => row,
        Err(error) => {
            let _ = connection.close().await;
            return Err(MySqlSessionError::Unavailable(message(&error)));
        }
    };
    let text = |index: usize| text_at(&row, index);
    let thread = text(0).and_then(|id| id.parse().ok()).unwrap_or_default();
    let server = MySqlServerInfo {
        version: text(1).unwrap_or_default(),
        database: text(2),
        read_only,
    };
    Ok(Session {
        connection,
        legacy,
        thread,
        server,
    })
}

/// Registers and starts the worker. `None` when the backend is shutting down
/// (the connection is then closed here).
pub(super) fn spawn(
    inner: &Arc<Inner>,
    state: Arc<AppState>,
    opened: Opened,
) -> Option<super::MySqlSession> {
    let (retire, retired) = watch::channel(false);
    let Some(key) = inner.mysql.register(&opened.connection_id, retire.clone()) else {
        let connection = opened.session.connection;
        inner
            .tasks
            .track_task(tokio::spawn(async move { drop(connection.close().await) }));
        return None;
    };
    let (requests, receive) = mpsc::channel(QUEUE);
    let (status, observe) = watch::channel(MySqlSessionStatus::Open);
    let tracker = Arc::new(Mutex::new(Tracker::default()));
    let kill = (opened.options.clone(), opened.session.thread);
    let (epoch, generation) = watch::channel(uuid::Uuid::new_v4());
    let shared = Arc::new(Shared {
        connection_id: opened.connection_id.clone(),
        server: opened.session.server.clone(),
        requests,
        retire,
        status: observe,
        epoch: generation,
        cancel: kill.clone(),
        socket_directory: opened
            .bridge
            .as_ref()
            .map(|bridge| Arc::downgrade(&bridge.directory)),
        tracker: tracker.clone(),
        next_id: std::sync::atomic::AtomicU64::new(0),
    });
    let owner = inner.clone();
    let default_database = opened.session.server.database.clone();
    let worker = Worker {
        epoch,
        pages: Default::default(),
        connection: opened.session.connection,
        legacy: opened.session.legacy,
        connection_id: opened.connection_id,
        resolved: opened.resolved,
        state,
        status,
        tracker,
        kill,
        current_database: default_database.clone(),
        default_database,
        server_version: opened.session.server.version.clone(),
    };
    let route = opened.route;
    let bridge = opened.bridge;
    inner.tasks.track_task(tokio::spawn(async move {
        worker.run(receive, retired).await;
        drop(bridge);
        drop(route);
        owner.mysql.remove(key);
    }));
    Some(super::MySqlSession(shared))
}

struct Worker {
    epoch: watch::Sender<uuid::Uuid>,
    pages: grid::Pages,
    connection: MySqlConnection,
    legacy: Option<encoding::Legacy>,
    connection_id: String,
    /// Secret and route applied; used for policy and the shared introspection.
    resolved: StoredConnection,
    state: Arc<AppState>,
    status: watch::Sender<MySqlSessionStatus>,
    tracker: Arc<Mutex<Tracker>>,
    /// Side connection target for interrupting an expired metadata request.
    kill: (MySqlConnectOptions, u64),
    /// The connection's default schema, pinned for scripts without one.
    default_database: Option<String>,
    /// `DATABASE()` as last observed on this connection.
    current_database: Option<String>,
    /// `VERSION()` at connect, for the schema-edit version gate.
    server_version: String,
}

impl Worker {
    /// Publishes `Closed` before any caller hears about the close, so a
    /// failed request and the status never disagree.
    async fn run(
        mut self,
        mut requests: mpsc::Receiver<Envelope>,
        mut retired: watch::Receiver<bool>,
    ) {
        let reason = loop {
            let next = tokio::select! {
                biased;
                _ = retired.wait_for(|retired| *retired) => break None,
                next = requests.recv() => next,
            };
            // Every handle dropped: nobody can use the session any more.
            let Some((id, request, reply)) = next else {
                break None;
            };
            // A cancelled request never runs; neither does one whose caller
            // is gone.
            let mut tracker = self.tracker.lock().await;
            if !tracker.start(id) {
                let _ = reply.send(Err(MySqlSessionError::Cancelled));
                continue;
            }
            if reply.is_closed() {
                tracker.finish(id);
                continue;
            }
            // Install this under the same lock as start(). A cancellation
            // between validation and the first write must not be missed.
            let operation_stop = if matches!(
                &request,
                Request::GridReview(..)
                    | Request::GridApply(_)
                    | Request::Export { .. }
                    | Request::SchemaApply(_)
            ) {
                let (stop, stopped) = watch::channel(false);
                tracker.stop_apply = Some(stop.clone());
                Some((stop, stopped))
            } else {
                None
            };
            drop(tracker);
            if matches!(&request, Request::Query { .. } | Request::SchemaApply(_)) {
                self.advance_epoch();
            }
            let grid_count = match &request {
                Request::GridApply(review) => Some(review.count()),
                _ => None,
            };
            // A schema apply runs on its own connection and its DDL may
            // already be committing; abandoning it would skip the audit and
            // hide the outcome, so it always runs to completion. Retirement
            // (and a cancel, through the tracker) stops it instead: the
            // running statement gets `KILL QUERY` and no further one runs,
            // and retirement takes effect once it reports.
            let outcome = if let Some((stop, stopped)) = operation_stop {
                if let Request::SchemaApply(edit) = request {
                    let work = self.schema_apply(*edit, stopped);
                    tokio::pin!(work);
                    let applied = tokio::select! {
                        biased;
                        applied = &mut work => applied,
                        // Drop the watch read guard before awaiting the executor.
                        _ = async { retired.wait_for(|retired| *retired).await.map(drop) } => {
                            stop.send_replace(true);
                            work.await
                        }
                    };
                    Ok(Reply::SchemaApply(applied))
                } else if let Request::Export {
                    database,
                    table,
                    sink,
                } = request
                {
                    tokio::select! {
                        biased;
                        _ = retired.wait_for(|retired| *retired) => Err(Failure::Fatal("MySQL session retired during export".into())),
                        result = self.export(&database, &table, sink, stopped, &reply) => result,
                    }
                } else {
                    self.grid(request, stopped, &mut retired).await
                }
            } else {
                tokio::select! {
                    biased;
                    // Abandoning a statement leaves the protocol state unknown,
                    // so the connection is dropped rather than closed politely.
                    _ = retired.wait_for(|retired| *retired) => {
                        self.status.send_replace(MySqlSessionStatus::Closed(None));
                        let _ = reply.send(Err(MySqlSessionError::Closed(None)));
                        return;
                    }
                    outcome = self.handle(request) => outcome,
                }
            };
            // A cancel holds this lock while it sends `KILL QUERY`, so the
            // next request cannot start under a kill meant for this one.
            let outcome = {
                let mut tracker = self.tracker.lock().await;
                tracker.finish(id);
                if tracker.cancel_state == CancelState::Sending {
                    Err(Failure::Fatal(UNCONFIRMED_KILL.into()))
                } else {
                    outcome
                }
            };
            match outcome {
                Ok(value) => {
                    let _ = reply.send(Ok(value));
                }
                Err(Failure::Request(error)) => {
                    let _ = reply.send(Err(error));
                }
                Err(Failure::Fatal(reason)) => {
                    self.status
                        .send_replace(MySqlSessionStatus::Closed(Some(reason.clone())));
                    // Unknown protocol state: drop without COM_QUIT.
                    let response = if let Some(total) = grid_count {
                        Ok(Reply::GridApply(super::Outcome {
                            applied: 0,
                            total,
                            error: Some(format!("{reason}. Check the stored rows before retrying")),
                            uncertain: true,
                        }))
                    } else {
                        Err(MySqlSessionError::Closed(Some(reason)))
                    };
                    let _ = reply.send(response);
                    return;
                }
            }
        };
        // Refuse new requests before the polite close finishes.
        self.status.send_replace(MySqlSessionStatus::Closed(reason));
        requests.close();
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(2), self.connection.close()).await;
    }

    async fn handle(&mut self, request: Request) -> Result<Reply, Failure> {
        match request {
            Request::Query {
                sql,
                database,
                confirmed,
            } => self
                .query(sql, database, confirmed)
                .await
                .map(Reply::Result),
            Request::Structure { database, table } => {
                // Use the same pinned peer, TLS identity and authentication
                // as cancellation. A separate socket isolates catalog timeouts.
                let options = &self.kill.0;
                let schema = if database.is_empty() {
                    self.resolved.database()
                } else {
                    &database
                };
                match tokio::time::timeout(METADATA_TIMEOUT, async {
                    let mut conn = options.connect().await.map_err(|e| message(&e))?;
                    let result =
                        crate::dispatch::introspect::mysql_structure(&mut conn, schema, &table)
                            .await;
                    let Err(catalog_error) = result else {
                        return result;
                    };
                    // Restricted catalog grants can still allow a column-only probe.
                    let target =
                        crate::qualified_table_name(&crate::DatabaseEngine::MySQL, schema, &table);
                    let description = conn
                        .describe(&format!("SELECT * FROM {target} LIMIT 0"))
                        .await
                        .map_err(|_| catalog_error)?;
                    Ok(crate::dispatch::relational::columns_only(
                        description
                            .columns()
                            .iter()
                            .map(|col| col.name().to_owned())
                            .collect(),
                    ))
                })
                .await
                {
                    Ok(result) => result
                        .map(|structure| Reply::Structure(structure_of(structure)))
                        .map_err(|error| Failure::Request(MySqlSessionError::Database(error))),
                    Err(_) => Err(Failure::Request(MySqlSessionError::Database(
                        TIMED_OUT.into(),
                    ))),
                }
            }
            Request::SchemaApply(_)
            | Request::GridApply(_)
            | Request::GridReview(..)
            | Request::Export { .. } => {
                unreachable!("handled by the run loop")
            }
            request => self.bounded_metadata(request).await,
        }
    }

    /// Plan 033: policy first (nothing runs on a refusal), then the engine
    /// executor on its own connection. Confirmed overrides are audited once
    /// the change may have run.
    async fn schema_apply(
        &mut self,
        edit: super::SchemaApplyRequest,
        stop: watch::Receiver<bool>,
    ) -> SessionApply {
        let policy = crate::safety::gate::resolved_policy(&self.resolved);
        let authorization = match assert_permitted(&policy, &WriteIntent::Ddl, edit.confirmed) {
            Ok(authorization) => authorization,
            Err(SafetyRefusal::Blocked { reason, .. }) => {
                return SessionApply::Blocked(reason.into())
            }
            Err(SafetyRefusal::NeedsConfirmation { .. }) => return SessionApply::NeedsConfirmation,
        };
        let outcome = crate::schema_edit::mysql::execute_until(
            &self.kill.0,
            &edit.baseline,
            &edit.draft,
            &edit.preview,
            stop,
        )
        .await;
        if outcome.may_have_changed() {
            if authorization.audit_disposition() == AuditDisposition::RequiredAfterSuccess {
                crate::safety::gate::record_override(
                    &self.state.pool,
                    &self.connection_id,
                    "mysql_schema_edit",
                    &WriteIntent::Ddl,
                )
                .await;
            }
            crate::app::touch_connection_activity(&self.state, &self.connection_id).await;
        }
        SessionApply::Finished(outcome)
    }

    /// Runs a metadata request on the session connection within
    /// `METADATA_TIMEOUT`. On expiry the request is interrupted with
    /// `KILL QUERY` and fails; only a request that still does not hand the
    /// connection back closes the session, since its state is then unknown.
    async fn bounded_metadata(&mut self, request: Request) -> Result<Reply, Failure> {
        let (options, thread) = self.kill.clone();
        let work = self.metadata(request);
        tokio::pin!(work);
        if let Ok(result) = tokio::time::timeout(METADATA_TIMEOUT, work.as_mut()).await {
            return result;
        }
        let interrupt = async move {
            let _ = tokio::time::timeout(KILL_TIMEOUT, kill_query(&options, thread)).await;
        };
        let (outcome, ()) = tokio::join!(
            tokio::time::timeout(METADATA_KILL_GRACE, work.as_mut()),
            interrupt
        );
        timed_out(outcome.ok())
    }

    async fn metadata(&mut self, request: Request) -> Result<Reply, Failure> {
        match request {
            Request::Databases => {
                let names = strings(
                    &mut self.connection,
                    "SELECT CAST(SCHEMA_NAME AS CHAR) FROM information_schema.SCHEMATA \
                     ORDER BY SCHEMA_NAME LIMIT ?",
                    &[],
                )
                .await?;
                let (names, truncated) = bounded(names.into_iter().map(first).collect());
                Ok(Reply::Databases(names, truncated))
            }
            Request::Objects(database) => self.objects(database).await.map(Reply::Objects),
            Request::Browse {
                database,
                table,
                offset,
                limit,
                sort,
            } => self
                .browse(&database, &table, offset, limit, sort)
                .await
                .map(Reply::Result),
            Request::Definition {
                database,
                kind,
                name,
            } => self
                .definition(&database, kind, &name)
                .await
                .map(Reply::Definition),
            Request::SchemaBaseline { database, table } => {
                let version = self.server_version.clone();
                crate::schema_edit::mysql::capture(
                    &mut self.connection,
                    &version,
                    &database,
                    &table,
                )
                .await
                .map(|baseline| Reply::SchemaBaseline(Box::new(baseline)))
                .map_err(|error| Failure::Request(MySqlSessionError::Database(error)))
            }
            Request::Query { .. }
            | Request::Export { .. }
            | Request::Structure { .. }
            | Request::SchemaApply(_)
            | Request::GridApply(_)
            | Request::GridReview(..) => {
                unreachable!("handled before the bounded metadata path")
            }
        }
    }

    async fn objects(&mut self, database: String) -> Result<MySqlObjects, Failure> {
        let schema = database.as_str();
        let tables = strings(
            &mut self.connection,
            "SELECT CAST(TABLE_NAME AS CHAR), CAST(TABLE_TYPE AS CHAR) \
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? \
             ORDER BY TABLE_NAME LIMIT ?",
            &[schema],
        )
        .await?;
        let routines = strings(
            &mut self.connection,
            "SELECT CAST(ROUTINE_NAME AS CHAR), CAST(ROUTINE_TYPE AS CHAR) \
             FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = ? \
             ORDER BY ROUTINE_NAME LIMIT ?",
            &[schema],
        )
        .await?;
        let events = strings(
            &mut self.connection,
            "SELECT CAST(EVENT_NAME AS CHAR) FROM information_schema.EVENTS \
             WHERE EVENT_SCHEMA = ? ORDER BY EVENT_NAME LIMIT ?",
            &[schema],
        )
        .await?;
        let triggers = strings(
            &mut self.connection,
            "SELECT CAST(TRIGGER_NAME AS CHAR), CAST(EVENT_OBJECT_TABLE AS CHAR) \
             FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? \
             ORDER BY TRIGGER_NAME LIMIT ?",
            &[schema],
        )
        .await?;
        Ok(objects_of(database, tables, routines, events, triggers))
    }

    async fn browse(
        &mut self,
        database: &str,
        table: &str,
        offset: u64,
        limit: u32,
        sort: Option<(String, bool)>,
    ) -> Result<MySqlResult, Failure> {
        // Unique indexes, the primary key first.
        let unique = strings(
            &mut self.connection,
            "SELECT CAST(INDEX_NAME AS CHAR), CAST(COLUMN_NAME AS CHAR), CAST(NULLABLE AS CHAR) \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND NON_UNIQUE = 0 \
             ORDER BY INDEX_NAME = 'PRIMARY' DESC, INDEX_NAME, SEQ_IN_INDEX LIMIT ?",
            &[database, table],
        )
        .await?;
        let key = unique_key(unique);
        // Reuse the fallback catalog lookup for validating a requested
        // column. Default browsing on an indexed table needs no extra query.
        let columns = if sort.is_some() || key.is_none() {
            strings(
                &mut self.connection,
                "SELECT CAST(COLUMN_NAME AS CHAR), CAST(DATA_TYPE AS CHAR), CAST(EXTRA AS CHAR) \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
                 ORDER BY ORDINAL_POSITION LIMIT ?",
                &[database, table],
            )
            .await?
        } else {
            Vec::new()
        };
        let sort = validated_sort(sort.as_ref(), &columns).map_err(Failure::Request)?;
        let order = match key {
            Some(columns) => BrowseOrder {
                columns,
                approximate: false,
            },
            // No key (or a view): every column in ordinal order.
            None => column_order(columns),
        };
        let sql = browse_sql(database, table, &order.columns, sort, offset, limit);
        let started = Instant::now();
        let mut collector = Collector::default();
        stream_into(&mut self.connection, &sql, &mut collector)
            .await
            .map_err(Failure::from_sqlx)?;
        let mut result = page(collector.finish(elapsed(started)), limit);
        result.approximate = order.approximate;
        if result.columns.is_empty() {
            let description = self
                .connection
                .describe(sql.as_str())
                .await
                .map_err(Failure::from_sqlx)?;
            result.columns = description
                .columns()
                .iter()
                .map(|column| column.name().to_owned())
                .collect();
        }
        self.pages.remember(database, table, &result);
        Ok(result)
    }

    async fn definition(
        &mut self,
        database: &str,
        kind: MySqlObjectKind,
        name: &str,
    ) -> Result<String, Failure> {
        let sql = definition_sql(database, kind, name);
        let row = self
            .connection
            .fetch_optional(sql.as_str())
            .await
            .map_err(Failure::from_sqlx)?
            .ok_or_else(|| {
                Failure::Request(MySqlSessionError::Database("Object not found".into()))
            })?;
        let column = row
            .columns()
            .iter()
            .position(|column| {
                let name = column.name();
                name.starts_with("Create ") || name == "SQL Original Statement"
            })
            .ok_or_else(|| {
                Failure::Request(MySqlSessionError::Database(
                    "The server returned no definition".into(),
                ))
            })?;
        let raw = row.try_get_raw(column).map_err(Failure::from_sqlx)?;
        if sqlx::ValueRef::is_null(&raw) {
            // Definitions of objects owned by other accounts can be hidden.
            return Err(Failure::Request(MySqlSessionError::Database(
                "The definition is not visible to this account".into(),
            )));
        }
        let bytes = <&[u8] as sqlx::Decode<sqlx::MySql>>::decode(raw).unwrap_or_default();
        Ok(super::rows::render(bytes, super::rows::CellKind::Text, 1024 * 1024).0)
    }

    async fn query(
        &mut self,
        sql: String,
        database: Option<String>,
        confirmed: bool,
    ) -> Result<MySqlResult, Failure> {
        if sql.trim().is_empty() {
            return Err(Failure::Request(MySqlSessionError::Database(
                "Nothing to run".into(),
            )));
        }
        let (intent, audit, single_read) =
            authorize(&self.resolved, &sql, confirmed).map_err(Failure::Request)?;
        let target = pinned_database(
            database,
            self.default_database.as_deref(),
            self.current_database.as_deref(),
        )
        .map_err(|reason| Failure::Request(MySqlSessionError::Database(reason)))?;
        if let Some(database) = target {
            self.connection
                .execute(format!("USE {}", quote_backtick(&database)).as_str())
                .await
                .map_err(Failure::from_sqlx)?;
            self.current_database = Some(database);
        }
        if let Some(legacy) = &self.legacy {
            legacy.enter(&mut self.connection, &sql).await?;
        }
        let result = self.run_editor_sql(&sql, intent, audit, single_read).await;
        if self.legacy.is_some() && !matches!(result, Err(Failure::Fatal(_))) {
            encoding::Legacy::restore(&mut self.connection).await?;
        }
        result
    }

    async fn run_editor_sql(
        &mut self,
        sql: &str,
        intent: WriteIntent,
        audit: AuditDisposition,
        single_read: bool,
    ) -> Result<MySqlResult, Failure> {
        if self.tracker.lock().await.cancel_state != CancelState::Active {
            return Err(Failure::Request(MySqlSessionError::Cancelled));
        }
        // Audited as soon as execution starts: a script that fails part way
        // may already have changed data.
        if audit == AuditDisposition::RequiredAfterSuccess {
            crate::safety::gate::record_override(
                &self.state.pool,
                &self.connection_id,
                "mysql_query",
                &intent,
            )
            .await;
            if self.tracker.lock().await.cancel_state != CancelState::Active {
                return Err(Failure::Request(MySqlSessionError::Cancelled));
            }
        }
        let started = Instant::now();
        let mut collector = Collector::default();
        let result = stream_into(&mut self.connection, sql, &mut collector).await;
        let runtime = elapsed(started);
        // Stop targeting this request before DESCRIBE, DATABASE() or restoration
        // of session settings. A late side connection must leave them alone.
        let state = {
            let mut tracker = self.tracker.lock().await;
            tracker.running = None;
            tracker.cancel_state
        };
        if let Err(failure) = editor_outcome(result, state, single_read) {
            if matches!(failure, Failure::Request(_)) {
                // The script may have switched databases before failing.
                self.refresh_database().await?;
            }
            return Err(failure);
        }
        // An empty SELECT carries no row to name its columns; describe it.
        if single_read && !collector.has_columns() {
            if let Ok(described) = self.connection.describe(sql).await {
                collector.set_columns(
                    described
                        .columns()
                        .iter()
                        .map(|column| column.name().to_owned())
                        .collect(),
                );
            }
        }
        self.refresh_database().await?;
        let mut result = collector.finish(runtime);
        result.database = self.current_database.clone();
        Ok(result)
    }

    /// Re-reads `DATABASE()`; a statement error keeps the last known value.
    async fn refresh_database(&mut self) -> Result<(), Failure> {
        match self.connection.fetch_one("SELECT DATABASE()").await {
            Ok(row) => {
                self.current_database = text_at(&row, 0);
                Ok(())
            }
            Err(error) => match Failure::from_sqlx(error) {
                Failure::Fatal(reason) => Err(Failure::Fatal(reason)),
                Failure::Request(_) => Ok(()),
            },
        }
    }
}

const UNCONFIRMED_KILL: &str =
    "Could not confirm MySQL cancellation. Check the statement outcome before retrying";

pub(super) fn editor_outcome(
    result: Result<(), sqlx::Error>,
    state: CancelState,
    single_read: bool,
) -> Result<(), Failure> {
    if state == CancelState::Sending {
        return Err(Failure::Fatal(UNCONFIRMED_KILL.into()));
    }
    result.map_err(Failure::from_sqlx)?;
    // SLEEP() can return a normal row on KILL QUERY. Only discard a read
    // after the server acknowledged the kill. Preserve confirmed writes.
    if single_read && state == CancelState::Acknowledged {
        return Err(Failure::Request(MySqlSessionError::Cancelled));
    }
    Ok(())
}

/// The database a script runs in: the document's, else the connection
/// default. With neither, a script may only run while the session has no
/// database, so it never silently runs where another tab left the session.
pub(super) fn pinned_database(
    requested: Option<String>,
    default: Option<&str>,
    current: Option<&str>,
) -> Result<Option<String>, String> {
    if let Some(database) = requested.filter(|database| !database.trim().is_empty()) {
        return Ok(Some(database));
    }
    if let Some(database) = default.filter(|database| !database.trim().is_empty()) {
        return Ok(Some(database.to_owned()));
    }
    match current {
        None => Ok(None),
        Some(current) => Err(format!(
            "Choose a database for this tab; the session is currently using `{current}`"
        )),
    }
}

const TIMED_OUT: &str = "Request timed out and was stopped; the session is still open";

/// Outcome of an expired metadata request after `KILL QUERY`: `None` when
/// it did not hand the connection back within the grace period.
pub(super) fn timed_out<T>(outcome: Option<Result<T, Failure>>) -> Result<T, Failure> {
    match outcome {
        // It finished just as the kill was sent.
        Some(Ok(value)) => Ok(value),
        Some(Err(Failure::Fatal(reason))) => Err(Failure::Fatal(reason)),
        Some(Err(Failure::Request(_))) => Err(Failure::Request(MySqlSessionError::Database(
            TIMED_OUT.into(),
        ))),
        None => Err(Failure::Fatal(
            "Request timed out and could not be stopped; the connection was closed".into(),
        )),
    }
}

/// Streams a script into the collector.
async fn stream_into(
    connection: &mut MySqlConnection,
    sql: &str,
    collector: &mut Collector,
) -> Result<(), sqlx::Error> {
    let mut stream = connection.fetch_many(sql);
    while let Some(item) = stream.try_next().await? {
        match item {
            Either::Left(done) => collector.done(done.rows_affected()),
            Either::Right(row) => collector.row(&row),
        }
    }
    Ok(())
}

/// The native query policy: statements are classified with the shared SQL
/// classifier (unknown syntax is treated as a possible write) and checked
/// against the record's read-only flag and safety level. Also reports whether
/// the script is a single read, for column description.
pub(super) fn authorize(
    connection: &StoredConnection,
    sql: &str,
    confirmed: bool,
) -> Result<(WriteIntent, AuditDisposition, bool), MySqlSessionError> {
    let classes = crate::postgres::sql_class::classify_script_dialect(
        sql,
        crate::postgres::sql_class::SqlDialect::MySql,
    );
    let single_read = classes.len() == 1
        && matches!(classes[0], crate::postgres::sql_class::StatementClass::Read);
    let intent = WriteIntent::Statement { classes };
    let policy = crate::safety::gate::resolved_policy(connection);
    match assert_permitted(&policy, &intent, confirmed) {
        Ok(authorization) => Ok((intent, authorization.audit_disposition(), single_read)),
        Err(SafetyRefusal::Blocked { reason, .. }) => {
            Err(MySqlSessionError::ReadOnly(reason.into()))
        }
        Err(SafetyRefusal::NeedsConfirmation { statements }) => {
            Err(MySqlSessionError::NeedsConfirmation(statements))
        }
    }
}

/// Request failures keep the session; fatal ones close it.
#[derive(Debug)]
pub(super) enum Failure {
    Request(MySqlSessionError),
    Fatal(String),
}

impl Failure {
    pub(super) fn from_sqlx(error: sqlx::Error) -> Self {
        if is_fatal(&error) {
            Self::Fatal(message(&error))
        } else if number(&error) == Some(1317) {
            Self::Request(MySqlSessionError::Cancelled)
        } else {
            Self::Request(MySqlSessionError::Database(message(&error)))
        }
    }
}

/// SQLx's generic code() returns SQLSTATE, not the MySQL error number.
fn number(error: &sqlx::Error) -> Option<u16> {
    error
        .as_database_error()?
        .try_downcast_ref::<MySqlDatabaseError>()
        .map(MySqlDatabaseError::number)
}

/// Transport and protocol failures, and server errors that end the
/// connection, are fatal. Ordinary statement errors are not.
pub(super) fn is_fatal(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Database(_) => {
            // 1053 shutdown in progress, 1927/4031 connection killed or idle
            // timeout, 3169 session killed, 2006/2013 server gone or lost.
            matches!(number(error), Some(1053 | 1927 | 4031 | 3169 | 2006 | 2013))
        }
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::PoolClosed
        | sqlx::Error::PoolTimedOut => true,
        _ => false,
    }
}

fn message(error: &sqlx::Error) -> String {
    match error {
        // The driver includes both the MySQL error number and SQLSTATE.
        sqlx::Error::Database(error) => error.to_string(),
        sqlx::Error::Io(error) => format!("Connection lost: {error}"),
        error => error.to_string(),
    }
}

fn elapsed(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// Runs a bound catalog query whose last placeholder is the item limit.
/// Every selected column must be cast to text.
async fn strings(
    connection: &mut MySqlConnection,
    sql: &str,
    binds: &[&str],
) -> Result<Vec<Vec<String>>, Failure> {
    let mut query = sqlx::query(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query = query.bind((MYSQL_MAX_CATALOG_ITEMS + 1) as u64);
    let rows = query
        .fetch_all(connection)
        .await
        .map_err(Failure::from_sqlx)?;
    Ok(rows
        .iter()
        .map(|row| {
            (0..row.columns().len())
                .map(|index| {
                    row.try_get::<Option<String>, _>(index)
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect())
}

fn first(row: Vec<String>) -> String {
    row.into_iter().next().unwrap_or_default()
}

/// One text-protocol value as a string; `None` for NULL.
fn text_at(row: &MySqlRow, index: usize) -> Option<String> {
    row.try_get_raw(index)
        .ok()
        .filter(|raw| !sqlx::ValueRef::is_null(raw))
        .and_then(|raw| <&str as sqlx::Decode<sqlx::MySql>>::decode(raw).ok())
        .map(str::to_owned)
}

/// How a browse page is ordered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BrowseOrder {
    pub columns: Vec<String>,
    /// Not a total order: pages may overlap or skip rows.
    pub approximate: bool,
}

/// The first unique index (primary key first) whose key parts are all plain,
/// non-null columns. Rows are `[index, column, nullable]` in index order;
/// functional key parts have no column name.
pub(super) fn unique_key(rows: Vec<Vec<String>>) -> Option<Vec<String>> {
    let mut indexes: Vec<(String, Vec<String>, bool)> = Vec::new();
    for row in rows {
        let mut row = row.into_iter();
        let index = row.next().unwrap_or_default();
        let column = row.next().unwrap_or_default();
        let nullable = row.next().unwrap_or_default();
        let usable = !column.is_empty() && !nullable.eq_ignore_ascii_case("YES");
        match indexes.last_mut() {
            Some((name, columns, ok)) if *name == index => {
                columns.push(column);
                *ok &= usable;
            }
            _ => indexes.push((index, vec![column], usable)),
        }
    }
    indexes
        .into_iter()
        .find(|(_, _, usable)| *usable)
        .map(|(_, columns, _)| columns)
}

/// Fallback order for objects without a usable unique key: every column in
/// ordinal order. Large text, binary, JSON and spatial values cannot be
/// ordered exactly, so they are left out and the order is approximate.
/// Rows are `[column, data type]`.
pub(super) fn column_order(rows: Vec<Vec<String>>) -> BrowseOrder {
    let mut columns = Vec::new();
    let mut approximate = false;
    for row in rows {
        let mut row = row.into_iter();
        let column = row.next().unwrap_or_default();
        let data_type = row.next().unwrap_or_default().to_ascii_lowercase();
        if column.is_empty() || inexact_order(&data_type) {
            approximate = true;
        } else {
            columns.push(column);
        }
    }
    approximate |= columns.is_empty();
    BrowseOrder {
        columns,
        approximate,
    }
}

fn inexact_order(data_type: &str) -> bool {
    matches!(
        data_type,
        "tinytext"
            | "text"
            | "mediumtext"
            | "longtext"
            | "tinyblob"
            | "blob"
            | "mediumblob"
            | "longblob"
            | "json"
            | "vector"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
            | "geomcollection"
    )
}

/// Caps a list at the catalog budget; the flag reports the cut.
pub(super) fn bounded<T>(mut items: Vec<T>) -> (Vec<T>, bool) {
    let truncated = items.len() > MYSQL_MAX_CATALOG_ITEMS;
    items.truncate(MYSQL_MAX_CATALOG_ITEMS);
    (items, truncated)
}

/// Splits catalog rows into the tree's kinds. Tables include system and
/// versioned tables; MariaDB sequences are listed as tables.
pub(super) fn objects_of(
    database: String,
    tables: Vec<Vec<String>>,
    routines: Vec<Vec<String>>,
    events: Vec<Vec<String>>,
    triggers: Vec<Vec<String>>,
) -> MySqlObjects {
    let mut truncated = false;
    let mut cap = |rows: Vec<Vec<String>>| {
        let (rows, cut) = bounded(rows);
        truncated |= cut;
        rows
    };
    let (mut table_names, mut views) = (Vec::new(), Vec::new());
    for mut row in cap(tables) {
        let kind = row.pop().unwrap_or_default();
        let name = row.pop().unwrap_or_default();
        if kind.ends_with("VIEW") {
            views.push(name);
        } else {
            table_names.push(name);
        }
    }
    let routines = cap(routines)
        .into_iter()
        .map(|mut row| {
            let kind = row.pop().unwrap_or_default();
            MySqlRoutine {
                name: row.pop().unwrap_or_default(),
                kind: if kind.eq_ignore_ascii_case("FUNCTION") {
                    MySqlRoutineKind::Function
                } else {
                    MySqlRoutineKind::Procedure
                },
            }
        })
        .collect();
    let events = cap(events).into_iter().map(first).collect();
    let triggers = cap(triggers)
        .into_iter()
        .map(|mut row| {
            let table = row.pop().unwrap_or_default();
            MySqlTrigger {
                name: row.pop().unwrap_or_default(),
                table,
            }
        })
        .collect();
    MySqlObjects {
        database,
        tables: table_names,
        views,
        routines,
        events,
        triggers,
        truncated,
    }
}

/// The native grid can only name a column from the loaded SELECT *.
/// Never accept an expression, ordinal or an invisible column in its place.
pub(super) fn validated_sort<'a>(
    sort: Option<&'a (String, bool)>,
    columns: &[Vec<String>],
) -> Result<Option<(&'a str, bool)>, MySqlSessionError> {
    let Some((name, descending)) = sort else {
        return Ok(None);
    };
    if name.is_empty()
        || name.contains('\0')
        || !columns.iter().any(|row| {
            row.first() == Some(name)
                && row.get(2).is_some_and(|extra| {
                    !extra
                        .split([' ', ','])
                        .any(|word| word.eq_ignore_ascii_case("INVISIBLE"))
                })
        })
    {
        return Err(MySqlSessionError::Database(
            "The selected sort column is unavailable. Reload the table".into(),
        ));
    }
    Ok(Some((name.as_str(), *descending)))
}

/// `limit + 1` rows so the caller can tell whether another page exists.
pub(super) fn browse_sql(
    database: &str,
    table: &str,
    key: &[String],
    sort: Option<(&str, bool)>,
    offset: u64,
    limit: u32,
) -> String {
    let mut terms = Vec::new();
    if let Some((column, descending)) = sort {
        let direction = if descending { "DESC" } else { "ASC" };
        terms.push(format!("{} {direction}", quote_backtick(column)));
    }
    for column in key {
        if sort.is_none_or(|(name, _)| !name.eq_ignore_ascii_case(column)) {
            terms.push(quote_backtick(column));
        }
    }
    let order = if terms.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", terms.join(", "))
    };
    format!(
        "SELECT * FROM {}.{}{order} LIMIT {} OFFSET {offset}",
        quote_backtick(database),
        quote_backtick(table),
        u64::from(limit) + 1
    )
}

/// Trims the look-ahead row. `truncated` stays only for a byte-budget cut
/// inside the page itself; the rows it dropped belong to the next page, so
/// the caller advances by the rows kept, never by `limit`.
pub(super) fn page(mut result: MySqlResult, limit: u32) -> MySqlResult {
    let limit = limit as usize;
    let returned = (result.total_rows as usize).min(limit);
    result.rows.truncate(limit);
    result.truncated = result.rows.len() < returned;
    result.has_more = result.total_rows as usize > limit || result.truncated;
    result.total_rows = returned as u64;
    result
}

pub(super) fn definition_sql(database: &str, kind: MySqlObjectKind, name: &str) -> String {
    let keyword = match kind {
        MySqlObjectKind::Table => "TABLE",
        MySqlObjectKind::View => "VIEW",
        MySqlObjectKind::Procedure => "PROCEDURE",
        MySqlObjectKind::Function => "FUNCTION",
        MySqlObjectKind::Event => "EVENT",
        MySqlObjectKind::Trigger => "TRIGGER",
    };
    format!(
        "SHOW CREATE {keyword} {}.{}",
        quote_backtick(database),
        quote_backtick(name)
    )
}

fn structure_of(structure: crate::TableStructure) -> MySqlStructure {
    MySqlStructure {
        primary_key: structure.primary_key.unwrap_or_default(),
        columns: structure
            .columns
            .into_iter()
            .map(|column| MySqlColumn {
                name: column.name,
                data_type: column.data_type,
                nullable: column.nullable,
                default_value: column.default_value,
                primary_key: column.is_primary_key,
                generated: column.derivation_kind,
            })
            .collect(),
        indexes: structure
            .indexes
            .into_iter()
            .map(|index| MySqlIndex {
                name: index.name,
                columns: index.columns,
                unique: index.is_unique,
                primary: index.is_primary,
                method: index.method,
            })
            .collect(),
        foreign_keys: structure
            .foreign_keys
            .into_iter()
            .map(|key| MySqlForeignKey {
                name: key.name,
                columns: key.columns,
                referenced_schema: key.referenced_schema,
                referenced_table: key.referenced_table,
                referenced_columns: key.referenced_columns,
                on_update: key.on_update,
                on_delete: key.on_delete,
            })
            .collect(),
        constraints: structure
            .constraints
            .into_iter()
            .map(|constraint| MySqlConstraint {
                name: constraint.name,
                kind: constraint.kind,
                definition: constraint.definition,
            })
            .collect(),
    }
}

/// `KILL QUERY` from a short side connection, whatever is running. Only the
/// worker uses this, for its own expired request.
pub(super) async fn kill_query(options: &MySqlConnectOptions, thread: u64) -> Result<(), String> {
    if thread == 0 {
        return Err(UNKNOWN_THREAD.into());
    }
    let mut connection = options.connect().await.map_err(|error| message(&error))?;
    let result = kill(&mut connection, thread)
        .await
        .map_err(|error| message(&error));
    let _ = connection.close().await;
    result
}

const UNKNOWN_THREAD: &str = "The session's server thread is unknown";

async fn kill(connection: &mut MySqlConnection, thread: u64) -> Result<(), sqlx::Error> {
    connection
        .execute(format!("KILL QUERY {thread}").as_str())
        .await
        .map(drop)
}

/// Cancels request `id`: withdraws it while queued; while it runs, sends
/// `KILL QUERY` with the tracker locked, so the worker cannot finish it and
/// start another request in between. Anything else is left alone.
pub(super) async fn cancel(
    options: &MySqlConnectOptions,
    thread: u64,
    tracker: &Mutex<Tracker>,
    id: u64,
) -> Result<MySqlCancel, String> {
    let stop_apply = {
        let mut tracker = tracker.lock().await;
        match tracker.cancel(id) {
            Target::Queued => return Ok(MySqlCancel::Withdrawn),
            Target::Idle => return Ok(MySqlCancel::Finished),
            Target::Running => tracker.stop_apply.clone(),
        }
    };
    // Schema, grid and export executors own cancellation of multi-step work.
    if let Some(stop) = stop_apply {
        stop.send_replace(true);
        return Ok(MySqlCancel::Interrupted);
    }
    if thread == 0 {
        return Err(UNKNOWN_THREAD.into());
    }
    // Connect before taking the lock so the worker is not held up by it.
    let mut connection = options.connect().await.map_err(|error| message(&error))?;
    let result = {
        let mut tracker = tracker.lock().await;
        if tracker.running == Some(id) && tracker.cancel_state == CancelState::Requested {
            // The outer timeout can drop this future at the await. The worker
            // must retire the socket if the server may still process the kill.
            tracker.cancel_state = CancelState::Sending;
            match kill(&mut connection, thread).await {
                Ok(()) => {
                    tracker.cancel_state = CancelState::Acknowledged;
                    Ok(MySqlCancel::Interrupted)
                }
                Err(error) => {
                    if matches!(error, sqlx::Error::Database(_)) {
                        tracker.cancel_state = CancelState::Requested;
                    }
                    Err(message(&error))
                }
            }
        } else {
            Ok(MySqlCancel::Finished)
        }
    };
    let _ = connection.close().await;
    result
}
