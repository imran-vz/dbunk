//! One native socket or one HTTP session identity per open connection.
//! Never replace a lost stateful session with a new, empty session.
use super::bounded::{
    self, ClickHouseError as Error, ClickHouseErrorKind as Kind, ClickHouseRows, Limits,
};
use super::{as_ch, native, settings};
use crate::StoredConnection;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};

/// A request may read metadata, check rows and issue a batch in sequence.
/// ClickHouse can still own the previous query_id after the final packet.
pub(crate) struct RequestId {
    logical: String,
    statement: std::sync::Mutex<Statement>,
}

enum Statement {
    Pending,
    Active(String),
    Stopped,
}

impl RequestId {
    #[cfg(any(test, feature = "isolated-profile"))]
    pub(crate) fn new(logical: &str) -> Self {
        Self {
            logical: logical.to_owned(),
            statement: std::sync::Mutex::new(Statement::Pending),
        }
    }

    fn begin(&self, user: bool) -> Result<String, Error> {
        let mut state = self
            .statement
            .lock()
            .map_err(|_| Error::refused("ClickHouse request unavailable"))?;
        let id = match &*state {
            Statement::Stopped => return Err(Error::refused("ClickHouse request cancelled")),
            Statement::Pending if user => self.logical.clone(),
            _ => uuid::Uuid::new_v4().to_string(),
        };
        *state = Statement::Active(id.clone());
        Ok(id)
    }

    #[cfg(any(test, feature = "isolated-profile"))]
    pub(crate) fn stop(&self) -> Option<String> {
        match std::mem::replace(&mut *self.statement.lock().ok()?, Statement::Stopped) {
            Statement::Active(id) => Some(id),
            _ => None,
        }
    }
}

/// The wire decoders keep their column metadata across flushes and move
/// only complete rows out. Reaching a local limit is never successful EOF.
pub(super) enum Output {
    Grid,
    Copy(tokio::sync::mpsc::Sender<Vec<Option<String>>>),
    #[cfg(feature = "isolated-profile")]
    Table(crate::backend::table_stream::Sink),
    #[cfg(feature = "isolated-profile")]
    Rows(crate::backend::table_stream::RowWriter),
}

impl Output {
    pub(super) fn streaming(&self) -> bool {
        !matches!(self, Self::Grid)
    }

    pub(super) async fn flush(&mut self, rows: &mut ClickHouseRows) -> Result<(), Error> {
        if !self.streaming() || rows.columns.is_empty() {
            return Ok(());
        }
        if rows.truncated.is_some() {
            return Err(Error::new(
                Kind::Protocol,
                "ClickHouse export block exceeds the size limit",
            ));
        }
        if let Self::Copy(tx) = self {
            for row in std::mem::take(&mut rows.rows) {
                tx.send(row)
                    .await
                    .map_err(|_| Error::refused("Copy destination closed"))?;
            }
            return Ok(());
        }
        #[cfg(feature = "isolated-profile")]
        {
            if matches!(self, Self::Table(_)) {
                let Self::Table(sink) = std::mem::replace(self, Self::Grid) else {
                    unreachable!()
                };
                let columns = rows.columns.iter().map(|c| c.name.clone()).collect();
                *self = Self::Rows(
                    sink.start(columns)
                        .map_err(|e| Error::new(Kind::Protocol, e))?,
                );
            }
            if let Self::Rows(writer) = self {
                for row in std::mem::take(&mut rows.rows) {
                    writer
                        .push(row)
                        .await
                        .map_err(|e| Error::new(Kind::Protocol, e))?;
                }
            }
        }
        Ok(())
    }
}

enum State {
    Http { id: String, established: bool },
    Native(Option<native::Socket>),
}

pub(crate) struct Driver {
    connection: StoredConnection,
    query_timeout: Option<Duration>,
    browse_timeout: Option<Duration>,
    state: Option<Mutex<Option<State>>>,
    closed: watch::Sender<bool>,
}

pub(super) fn millis(value: u32) -> Duration {
    Duration::from_millis(u64::from(value))
}

impl Driver {
    #[cfg(feature = "isolated-profile")]
    pub(crate) fn aggregate_output(&self) -> Option<&str> {
        as_ch(&self.connection)
            .ok()?
            .options
            .clickhouse_aggregate_output
            .as_deref()
    }

    pub(crate) fn query_timeout(&self, default: Duration) -> Duration {
        self.query_timeout.unwrap_or(default)
    }

    pub(crate) fn browse_timeout(&self, default: Duration) -> Duration {
        self.browse_timeout.unwrap_or(default)
    }

    pub(super) fn catalog_deadline(&self) -> Option<tokio::time::Instant> {
        self.browse_timeout
            .map(|timeout| tokio::time::Instant::now() + timeout)
    }

    pub(crate) fn new(connection: StoredConnection) -> Result<Self, Error> {
        let ch = as_ch(&connection).map_err(Error::refused)?;
        settings::validate(ch).map_err(Error::refused)?;
        let state = if ch.options.clickhouse_native {
            Some(State::Native(None))
        } else if ch.options.clickhouse_session {
            Some(State::Http {
                id: uuid::Uuid::new_v4().to_string(),
                established: false,
            })
        } else {
            None
        };
        Ok(Self {
            query_timeout: ch.options.clickhouse_query_timeout_ms.map(millis),
            browse_timeout: ch.options.clickhouse_browse_timeout_ms.map(millis),
            connection,
            state: state.map(|lane| Mutex::new(Some(lane))),
            closed: watch::channel(false).0,
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self.closed.borrow()
            || self
                .state
                .as_ref()
                .is_some_and(|lane| lane.try_lock().is_ok_and(|slot| slot.is_none()))
    }

    pub(crate) fn close(&self) {
        self.closed.send_replace(true);
        if let Some(slot) = &self.state {
            if let Ok(mut state) = slot.try_lock() {
                state.take();
            }
        }
    }

    pub(crate) async fn probe(&self, timeout: Duration) -> Result<(), Error> {
        let limits = Limits {
            max_rows: 1,
            max_bytes: 4096,
            timeout,
        };
        self.run("SELECT 1", None, limits, true)
            .await
            .and_then(|rows| super::check_probe(&rows))
    }

    pub(crate) async fn run(
        &self,
        sql: &str,
        id: Option<&RequestId>,
        limits: Limits,
        user: bool,
    ) -> Result<ClickHouseRows, Error> {
        self.run_with_output(sql, id, limits, user, Output::Grid)
            .await
    }

    /// A single, backpressured read for compatibility transfers. A closed
    /// channel is not success until the server has finished the query.
    pub(crate) async fn copy_rows(
        &self,
        sql: &str,
        tx: tokio::sync::mpsc::Sender<Vec<Option<String>>>,
    ) -> Result<(), String> {
        let limits = Limits {
            max_rows: 1_000_000,
            max_bytes: 64 * 1024 * 1024,
            timeout: self.query_timeout(Duration::from_secs(300)),
        };
        let result = self
            .run_with_output(sql, None, limits, false, Output::Copy(tx))
            .await
            .map_err(|e| e.message)?;
        if result.columns.is_empty() || result.truncated.is_some() {
            return Err("Incomplete ClickHouse copy response".into());
        }
        Ok(())
    }

    #[cfg(feature = "isolated-profile")]
    pub(crate) async fn export(
        &self,
        sql: &str,
        id: &RequestId,
        limits: Limits,
        sink: crate::backend::table_stream::Sink,
    ) -> Result<(), Error> {
        self.run_with_output(sql, Some(id), limits, false, Output::Table(sink))
            .await
            .map(|_| ())
    }

    async fn run_with_output(
        &self,
        sql: &str,
        id: Option<&RequestId>,
        limits: Limits,
        user: bool,
        mut output: Output,
    ) -> Result<ClickHouseRows, Error> {
        let started = Instant::now();
        let mut closed = self.closed.subscribe();
        if self.is_closed() {
            return Err(Error::new(
                Kind::Lost,
                "ClickHouse session closed. Reconnect to continue",
            ));
        }
        let run = async {
            let statement = id.map(|request| request.begin(user)).transpose()?;
            let rows = self
                .perform(sql, statement.as_deref(), limits, user, &mut output)
                .await?;
            #[cfg(feature = "isolated-profile")]
            match output {
                Output::Table(_) => {
                    return Err(Error::new(
                        Kind::Protocol,
                        "ClickHouse export returned no metadata",
                    ))
                }
                Output::Rows(writer) => writer.finish().await.map_err(Error::refused)?,
                Output::Grid | Output::Copy(_) => (),
            }
            Ok::<_, Error>(rows)
        };
        let mut rows = tokio::select! {
            biased;
            _ = closed.changed() => return Err(Error::new(Kind::Lost, "ClickHouse session ended")),
            result = tokio::time::timeout(limits.timeout,run) =>
                result.map_err(|_| Error::new(Kind::Timeout, "ClickHouse request timed out"))??,
        };
        rows.runtime_ms = started.elapsed().as_millis() as u64;
        Ok(rows)
    }

    async fn perform(
        &self,
        sql: &str,
        id: Option<&str>,
        limits: Limits,
        user: bool,
        output: &mut Output,
    ) -> Result<ClickHouseRows, Error> {
        let Some(lane) = &self.state else {
            return bounded::http(&self.connection, sql, id, limits, user, None, output).await;
        };
        // Take exclusive ownership until an entire response settles. Aborting
        // mid-stream leaves the slot empty and drops any half-read TCP socket.
        let mut slot = lane.lock().await;
        let mut state = slot.take().ok_or_else(|| {
            Error::new(
                Kind::Lost,
                "ClickHouse session was interrupted. Reconnect to continue",
            )
        })?;
        let result = match &mut state {
            State::Http {
                id: session,
                established,
            } => {
                let result = bounded::http(
                    &self.connection,
                    sql,
                    id,
                    limits,
                    user,
                    Some((session, *established)),
                    output,
                )
                .await;
                if result.is_ok() {
                    *established = true;
                }
                result
            }
            State::Native(socket) => {
                let ch = as_ch(&self.connection).map_err(Error::refused)?;
                if socket.is_none() {
                    let timeout = ch
                        .options
                        .clickhouse_connect_timeout_ms
                        .map(millis)
                        .unwrap_or(limits.timeout);
                    *socket = Some(
                        tokio::time::timeout(timeout, native::connect(ch))
                            .await
                            .map_err(|_| {
                                Error::new(Kind::Timeout, "ClickHouse TCP login timed out")
                            })??,
                    );
                }
                native::query(
                    socket.as_mut().expect("opened above"),
                    ch,
                    sql,
                    id,
                    limits,
                    user,
                    output,
                )
                .await
            }
        };
        let synchronized = match &result {
            Ok(rows) => rows.truncated.is_none(),
            Err(error) => matches!(error.kind, Kind::Server | Kind::Refused),
        };
        if synchronized && !*self.closed.borrow() {
            *slot = Some(state);
        }
        result
    }

    /// An HTTP session is locked by its running query. Cancellation always
    /// uses a separate connection and never sends the session_id.
    pub(crate) async fn kill(&self, id: &str) {
        let mut record = self.connection.clone();
        if let StoredConnection::ClickHouse(ch) = &mut record {
            ch.options.clickhouse_session = false;
        }
        let Ok(driver) = Self::new(record) else {
            return;
        };
        let sql = format!("KILL QUERY WHERE query_id = '{}' ASYNC", super::escape(id));
        let limits = Limits {
            max_rows: 16,
            max_bytes: 64 * 1024,
            timeout: std::time::Duration::from_secs(5),
        };
        if let Err(error) = driver.run(&sql, None, limits, false).await {
            log::debug!("ClickHouse cancellation failed: {:?}", error.kind);
        }
    }
}

#[test]
fn stop_targets_the_current_statement_and_prevents_further_dispatch() {
    let request = RequestId::new("browse");
    let metadata = request.begin(false).unwrap();
    let data = request.begin(false).unwrap();
    assert_ne!(metadata, data);
    assert_eq!(request.stop(), Some(data));
    assert_eq!(request.stop(), None);
    assert!(request.begin(false).is_err());
}
