//! One native socket or one HTTP session identity per open connection.
//! Never replace a lost stateful session with a new, empty session.
use super::bounded::{
    self, ClickHouseError as Error, ClickHouseErrorKind as Kind, ClickHouseRows, Limits,
};
use super::{as_ch, native, settings};
use crate::StoredConnection;
use std::time::Instant;
use tokio::sync::{watch, Mutex};

enum State {
    Http { id: String, established: bool },
    Native(Option<native::Socket>),
}

pub(crate) struct Driver {
    connection: StoredConnection,
    state: Option<Mutex<Option<State>>>,
    closed: watch::Sender<bool>,
}

impl Driver {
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

    pub(crate) async fn run(
        &self,
        sql: &str,
        id: Option<&str>,
        limits: Limits,
        user: bool,
    ) -> Result<ClickHouseRows, Error> {
        let started = Instant::now();
        let mut closed = self.closed.subscribe();
        if self.is_closed() {
            return Err(Error::new(
                Kind::Lost,
                "ClickHouse session closed. Reconnect to continue",
            ));
        }
        let mut rows = tokio::select! {
            biased;
            _ = closed.changed() => return Err(Error::new(Kind::Lost, "ClickHouse session ended")),
            result = tokio::time::timeout(limits.timeout, self.perform(sql, id, limits, user)) =>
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
    ) -> Result<ClickHouseRows, Error> {
        let Some(lane) = &self.state else {
            return bounded::http(&self.connection, sql, id, limits, user, None).await;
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
                    *socket = Some(native::connect(ch).await?);
                }
                native::query(
                    socket.as_mut().expect("opened above"),
                    ch,
                    sql,
                    id,
                    limits,
                    user,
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
