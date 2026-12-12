use super::{Arc, Change, RowsAction, Uuid};
use dbunk_lib::backend::{
    grid_changes::{Outcome, Review},
    mysql_sessions::MySqlSession,
    remote::{self, RemoteSession},
    sqlite_session::SqliteSession,
};
#[derive(Clone)]
pub(crate) enum Driver {
    ClickHouse(dbunk_lib::backend::clickhouse::ClickHouseSession, Uuid),
    MySql(MySqlSession, Uuid),
    SQLite(Arc<SqliteSession>),
    Remote(RemoteSession, Uuid),
}
pub(super) enum Approved {
    Local(Review),
    Remote(remote::RowsReview),
}
impl Approved {
    pub(super) fn count(&self) -> usize {
        match self {
            Self::Local(r) => r.count(),
            Self::Remote(r) => r.count,
        }
    }
    pub(super) fn sql(&self) -> &str {
        match self {
            Self::Local(r) => r.sql(),
            Self::Remote(r) => &r.sql,
        }
    }
}
impl Driver {
    pub(super) fn current(&self) -> bool {
        match self {
            Self::ClickHouse(s, e) => !s.is_closed() && !s.read_only() && s.data_epoch() == *e,
            Self::MySql(session, epoch) => {
                session.data_epoch() == *epoch && !session.server().read_only
            }
            Self::SQLite(session) => !session.is_closed() && !session.info().read_only,
            Self::Remote(session, epoch) => {
                session.data_epoch() == Some(*epoch) && !session.read_only()
            }
        }
    }
    pub(super) async fn review(&self, change: Change) -> Result<Approved, String> {
        if !self.current() {
            return Err("Reload the page before editing".into());
        }
        match self {
            Self::ClickHouse(s, _) => s.review_rows(change).await.map(Approved::Local),
            Self::MySql(s, _) => s
                .review_rows(s.request_id(), change)
                .await
                .map(Approved::Local),
            Self::SQLite(s) => s.review_rows(s.ticket(), change).await.map(Approved::Local),
            Self::Remote(s, epoch) => {
                let action = match change.action {
                    RowsAction::Update { values } => remote::RowsAction::Update { values },
                    RowsAction::Insert => remote::RowsAction::Insert,
                    RowsAction::Delete => remote::RowsAction::Delete,
                };
                s.review_rows(remote::RowsChange {
                    epoch: *epoch,
                    database: change.namespace,
                    table: change.table,
                    columns: change.columns,
                    rows: change.rows,
                    action,
                })
                .await
                .map(Approved::Remote)
            }
        }
    }
    pub(super) async fn apply(&self, review: Approved) -> Result<Outcome, String> {
        match (self, review) {
            (Self::ClickHouse(s, _), Approved::Local(r)) => {
                s.apply_rows(r, &Uuid::new_v4().to_string()).await
            }
            (Self::MySql(s, _), Approved::Local(r)) => s.apply_rows(s.request_id(), r).await,
            (Self::SQLite(s), Approved::Local(r)) => s.apply_rows(s.ticket(), r).await,
            (Self::Remote(s, _), Approved::Remote(r)) => {
                let result = s.apply_rows(r, &Uuid::new_v4().to_string()).await?;
                Ok(Outcome {
                    applied: result.applied,
                    total: result.total,
                    error: result.error,
                    uncertain: result.uncertain,
                })
            }
            _ => Err("This review belongs to a different session".into()),
        }
    }
}
