//! The three drivers share a read-only navigator, result grid and structure
//! view. SQL generation, execution policy and cancellation stay in each driver.
use dbunk_lib::backend::{
    Backend,
    clickhouse::{
        ClickHouseCatalog, ClickHouseError, ClickHouseErrorKind, ClickHouseQueryOutcome,
        ClickHouseRows, ClickHouseSession, ClickHouseStructure,
    },
    remote::{EncryptedParameter, QueryOutcome, RemoteSession, Review},
};

pub enum Approval {
    Http,
    Remote { review: Review, encrypted: bool },
}

#[derive(Clone)]
pub enum TabularSession {
    Http(ClickHouseSession),
    Remote(RemoteSession),
}

impl TabularSession {
    pub async fn open(backend: &Backend, id: String, engine: &str) -> Result<Self, String> {
        match engine {
            "ClickHouse" => backend
                .open_clickhouse_session(id)
                .await
                .map(Self::Http)
                .map_err(|e| e.message),
            "SQL Server" | "Cassandra" => backend.open_remote_session(id).await.map(Self::Remote),
            _ => Err("Unsupported query engine".into()),
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Http(a), Self::Http(b)) => a.same(b),
            (Self::Remote(a), Self::Remote(b)) => a.same(b),
            _ => false,
        }
    }

    pub fn epoch(&self) -> Option<uuid::Uuid> {
        match self {
            Self::Remote(s) => s.data_epoch(),
            Self::Http(s) => Some(s.data_epoch()),
        }
    }

    pub fn closed(&self) -> bool {
        match self {
            Self::Http(s) => s.is_closed(),
            Self::Remote(s) => s.is_closed(),
        }
    }

    pub fn always_encrypted(&self) -> bool {
        matches!(self, Self::Remote(s) if !s.is_closed() && s.always_encrypted())
    }

    pub async fn close(&self) {
        match self {
            Self::Http(s) => s.close().await,
            Self::Remote(s) => s.close().await,
        }
    }

    pub async fn cancel(&self, id: &str) {
        match self {
            Self::Http(s) => s.cancel(id).await,
            Self::Remote(s) => s.cancel(id),
        }
    }

    fn error(&self, message: String) -> ClickHouseError {
        ClickHouseError {
            kind: if self.closed() {
                ClickHouseErrorKind::Lost
            } else {
                ClickHouseErrorKind::Server
            },
            message,
        }
    }

    pub async fn catalog(&self) -> Result<ClickHouseCatalog, ClickHouseError> {
        match self {
            Self::Http(s) => s.catalog().await,
            Self::Remote(s) => s.catalog().await.map_err(|e| self.error(e)),
        }
    }

    pub async fn query(
        &self,
        sql: &str,
        parameters: Option<Vec<EncryptedParameter>>,
        approval: Option<Approval>,
        id: &str,
    ) -> Result<QueryOutcome<Approval>, ClickHouseError> {
        let encrypted = parameters.is_some();
        if encrypted && !self.always_encrypted() {
            return Err(
                self.error("Always Encrypted requires an enabled SQL Server session".into())
            );
        }
        match self {
            Self::Http(s) => s
                .query(sql, matches!(approval, Some(Approval::Http)), id)
                .await
                .map(|outcome| match outcome {
                    ClickHouseQueryOutcome::Rows(rows) => QueryOutcome::Results(vec![rows]),
                    ClickHouseQueryOutcome::NeedsConfirmation(c) => {
                        QueryOutcome::NeedsConfirmation(c, Approval::Http)
                    }
                }),
            Self::Remote(s) => {
                let review = match approval {
                    Some(Approval::Remote {
                        review,
                        encrypted: reviewed,
                    }) if reviewed == encrypted => Some(review),
                    None => None,
                    _ => {
                        return Err(self
                            .error("Execution mode changed. Review the statement again.".into()));
                    }
                };
                let outcome = match parameters {
                    Some(parameters) => s.query_encrypted(sql, parameters, review, id).await,
                    None => s.query(sql, review, id).await,
                };
                match outcome.map_err(|e| self.error(e))? {
                    QueryOutcome::Results(rows) => Ok(QueryOutcome::Results(rows)),
                    QueryOutcome::NeedsConfirmation(classes, review) => {
                        Ok(QueryOutcome::NeedsConfirmation(
                            classes,
                            Approval::Remote { review, encrypted },
                        ))
                    }
                }
            }
        }
    }

    pub async fn browse(
        &self,
        db: &str,
        table: &str,
        order: Option<(&str, bool)>,
        offset: u64,
        limit: usize,
        id: &str,
    ) -> Result<ClickHouseRows, ClickHouseError> {
        match self {
            Self::Http(s) => s.browse(db, table, order, offset, limit, id).await,
            Self::Remote(s) => s
                .browse(db, table, order, offset, limit, id)
                .await
                .map_err(|e| self.error(e)),
        }
    }

    pub async fn structure(
        &self,
        db: &str,
        table: &str,
        id: &str,
    ) -> Result<ClickHouseStructure, ClickHouseError> {
        match self {
            Self::Http(s) => s.structure(db, table, id).await,
            Self::Remote(s) => s.structure(db, table, id).await.map_err(|e| self.error(e)),
        }
    }
}
