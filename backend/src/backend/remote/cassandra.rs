//! A cluster-aware CQL session. The remote session owns timeouts and cancellation.
//! Fetch one page at a time so stopping a query also stops page requests.
mod bundle;
mod paging;
mod settings;
mod tls;
mod topology;
mod values;

use super::{Endpoint, Limits, Rows};
use scylla::client::session::Session;
use scylla::deserialize::row::ColumnIterator;
use scylla::errors::{ExecutionError, NewSessionError, RequestAttemptError};
use scylla::frame::Compression;
use scylla::response::PagingState;
use scylla::statement::unprepared::Statement;
use scylla::statement::{Consistency, SerialConsistency};
pub(super) use settings::Settings;
use std::ops::ControlFlow;
use std::time::Duration;

pub(super) struct Client {
    session: Session,
    pages: paging::Cache,
    page_size: usize,
    reads: settings::GeneratedReads,
}

fn consistency(value: Option<&str>) -> Result<Consistency, String> {
    Ok(
        match value
            .unwrap_or("LOCAL_QUORUM")
            .trim()
            .to_ascii_uppercase()
            .as_str()
        {
            "ANY" => Consistency::Any,
            "ONE" => Consistency::One,
            "TWO" => Consistency::Two,
            "THREE" => Consistency::Three,
            "LOCAL_ONE" => Consistency::LocalOne,
            "QUORUM" => Consistency::Quorum,
            "LOCAL_QUORUM" => Consistency::LocalQuorum,
            "EACH_QUORUM" => Consistency::EachQuorum,
            "ALL" => Consistency::All,
            "SERIAL" => Consistency::Serial,
            "LOCAL_SERIAL" => Consistency::LocalSerial,
            _ => return Err("Invalid Cassandra consistency level".into()),
        },
    )
}

fn serial_consistency(value: Option<&str>) -> Result<SerialConsistency, String> {
    match consistency(value.or(Some("LOCAL_SERIAL")))? {
        Consistency::Serial => Ok(SerialConsistency::Serial),
        Consistency::LocalSerial => Ok(SerialConsistency::LocalSerial),
        _ => Err("Serial consistency must be SERIAL or LOCAL_SERIAL".into()),
    }
}

fn compression(value: Option<&str>) -> Result<Option<Compression>, String> {
    match value.unwrap_or("none").trim().to_ascii_lowercase().as_str() {
        "none" => Ok(None),
        "snappy" => Ok(Some(Compression::Snappy)),
        "lz4" => Ok(Some(Compression::Lz4)),
        _ => Err("Cassandra compression must be none, LZ4 or Snappy".into()),
    }
}

pub(super) fn validate(endpoint: &Endpoint) -> Result<(), String> {
    configuration(endpoint).map(drop)
}

pub(super) fn read_bundle(path: &str) -> Result<Vec<u8>, String> {
    bundle::validate_path(path)?;
    crate::postgres::tls::native::read_regular(path.as_ref())
        .map_err(|_| "Choose a readable Astra secure connect ZIP file of at most 1 MiB".into())
}

fn configuration(endpoint: &Endpoint) -> Result<topology::Routing, String> {
    if endpoint.cassandra_bundle.is_some() {
        bundle::validate(endpoint)?;
    } else {
        if endpoint.cassandra_bundle_sha256.is_some() {
            return Err("Missing the pinned Astra secure connect bundle".into());
        }
        tls::contact_points(&endpoint.host, endpoint.port)?;
    }
    tls::validate(endpoint)?;
    consistency(endpoint.consistency.as_deref())?;
    serial_consistency(endpoint.serial_consistency.as_deref())?;
    compression(endpoint.compression.as_deref())?;
    if endpoint.database.len() > 48
        || !endpoint
            .database
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("Use a Cassandra keyspace of up to 48 letters, digits or underscores".into());
    }
    if endpoint.user.is_empty() && !endpoint.password.is_empty() {
        return Err("A Cassandra password requires a username".into());
    }
    topology::Routing::from_endpoint(endpoint)
}

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint) -> Result<Self, String> {
        let routing = configuration(endpoint)?;
        let builder = if let Some(path) = &endpoint.cassandra_bundle {
            bundle::connect(endpoint, path, routing).await?
        } else {
            let (addresses, config) = tls::resolve(endpoint, &routing).await?;
            routing.builder(endpoint, &addresses)?.tls_context(config)
        };
        let settings = &endpoint.cassandra_settings;
        let (profile, reads) = settings.profiles(
            consistency(endpoint.consistency.as_deref())?,
            serial_consistency(endpoint.serial_consistency.as_deref())?,
        );
        let mut builder = settings
            .configure(builder)
            .default_execution_profile_handle(profile.into_handle())
            .driver_config_reporting(false)
            .compression(compression(endpoint.compression.as_deref())?);
        if !endpoint.user.is_empty() {
            builder = builder.user(&endpoint.user, &endpoint.password);
        }
        if !endpoint.database.is_empty() {
            builder = builder.use_keyspace(endpoint.database.clone(), true);
        }
        let session = builder.build().await.map_err(|error| match error {
            NewSessionError::UseKeyspaceError(_) => "Cassandra could not select that keyspace",
            _ => "Cassandra connection failed. Check contact points, TLS, credentials and cluster access",
        })?;
        Ok(Self {
            session,
            pages: paging::Cache::default(),
            page_size: endpoint.cassandra_page_size.unwrap_or(128) as usize,
            reads,
        })
    }

    /// The per-page timeout can be longer than the usual catalog budget.
    /// Keep the outer deadline for long sequences of small or empty pages.
    pub(super) fn catalog_budget(&self) -> Duration {
        self.session
            .get_default_execution_profile_handle()
            .to_profile()
            .get_request_timeout()
            .unwrap_or_default()
            .max(Duration::from_secs(30))
    }

    /// System metadata uses a read consistency even for write-only profiles.
    pub(super) async fn catalog(&mut self, sql: &str, limits: Limits) -> Result<Rows, String> {
        let mut statement = self.reads.statement(sql);
        statement.set_consistency(Consistency::One);
        self.execute(statement, limits).await
    }

    pub(super) async fn query(&mut self, sql: &str, limits: Limits) -> Result<Rows, String> {
        let keyspace = self.session.get_keyspace();
        let result = self.execute(Statement::new(sql), limits).await;
        // USE can change the session's keyspace even when the server returns
        // an error. DDL and non-row writes can also invalidate older cursors.
        if result.is_err()
            || self.session.get_keyspace() != keyspace
            || result.as_ref().is_ok_and(|rows| {
                rows.columns.is_empty()
                    || rows
                        .columns
                        .first()
                        .is_some_and(|(name, _)| name == "[applied]")
            })
        {
            self.pages = paging::Cache::default();
        }
        result
    }

    pub(super) async fn browse(
        &mut self,
        sql: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Rows, String> {
        let session = &self.session;
        let reads = &self.reads;
        let page_size = self.page_size as i32;
        let limits = Limits {
            max_rows: limit,
            max_bytes: super::catalog::BROWSE_BYTES,
        };
        self.pages
            .read(sql, offset, limit, |state, size, mut rows| async move {
                let statement = reads.statement(sql).with_page_size(size.min(page_size));
                let next = Self::fetch(session, statement, state, &mut rows, limits).await?;
                Ok((rows, next))
            })
            .await
    }

    pub(super) async fn export_table(
        &self,
        sql: &str,
        sink: crate::backend::table_stream::Sink,
    ) -> Result<(), String> {
        let statement = self
            .reads
            .statement(sql)
            .with_page_size(self.page_size.min(256) as i32);
        let mut state = PagingState::start();
        let mut page = Rows::default();
        let limits = Limits {
            max_rows: 256,
            max_bytes: 32 * 1024 * 1024,
        };
        let mut next =
            Self::fetch(&self.session, statement.clone(), state, &mut page, limits).await?;
        let mut writer = sink.start(page.columns.iter().map(|(name, _)| name.clone()).collect())?;
        let metadata = Rows::new(page.columns.clone()).bytes;
        loop {
            if page.truncated {
                return Err("A Cassandra export page exceeded 32 MiB. Lower the page size".into());
            }
            for row in std::mem::take(&mut page.rows) {
                writer.push(row).await?;
            }
            let Some(cursor) = next else {
                break;
            };
            if writer.cancelled() {
                return Err("Table export cancelled".into());
            }
            state = cursor;
            page.bytes = metadata;
            next = Self::fetch(&self.session, statement.clone(), state, &mut page, limits).await?;
        }
        writer.finish().await
    }

    async fn execute(&self, mut statement: Statement, limits: Limits) -> Result<Rows, String> {
        statement.set_page_size(limits.max_rows.saturating_add(1).min(self.page_size) as i32);
        let mut state = PagingState::start();
        let mut rows = Rows::new(Vec::new());
        while let Some(next) =
            Self::fetch(&self.session, statement.clone(), state, &mut rows, limits).await?
        {
            state = next;
        }
        Ok(rows)
    }

    async fn fetch(
        session: &Session,
        statement: Statement,
        state: PagingState,
        rows: &mut Rows,
        limits: Limits,
    ) -> Result<Option<PagingState>, String> {
        let (result, next) = session
            .query_single_page(statement, (), state.clone())
            .await
            .map_err(query_error)?;
        if !result.is_rows() {
            if state != PagingState::start() || !next.finished() {
                return Err("Cassandra returned an unexpected response while paging".into());
            }
            // DDL and non-conditional DML have no server-supplied affected count.
            return Ok(None);
        }
        let page = result
            .into_rows_result()
            .map_err(|_| "Invalid Cassandra result metadata")?;
        let columns = page
            .column_specs()
            .iter()
            .map(|spec| (spec.name().to_owned(), spec.typ().to_string()))
            .collect::<Vec<_>>();
        if rows.columns.is_empty() {
            let first = Rows::new(columns);
            if first.bytes > limits.max_bytes {
                rows.truncated = true;
                return Ok(None);
            }
            *rows = first;
        } else if rows.columns != columns {
            return Err("Cassandra result columns changed between pages".into());
        }
        let records = page
            .rows::<ColumnIterator>()
            .map_err(|_| "Invalid Cassandra result types")?;
        for record in records {
            if rows.rows.len() >= limits.max_rows {
                rows.truncated = true;
                return Ok(None);
            }
            let record = record.map_err(|_| "Invalid Cassandra result row")?;
            let Some(values) = values::decode(record, limits.max_bytes.saturating_sub(rows.bytes))?
            else {
                rows.truncated = true;
                return Ok(None);
            };
            if !rows.push(values, limits) {
                return Ok(None);
            }
        }
        match next.into_paging_control_flow() {
            ControlFlow::Break(()) => Ok(None),
            ControlFlow::Continue(cursor) if cursor == state => {
                Err("Cassandra repeated the previous paging state".into())
            }
            ControlFlow::Continue(cursor) => Ok(Some(cursor)),
        }
    }
}

// Server error messages can echo CQL literals, including passwords in CREATE ROLE.
fn query_error(error: ExecutionError) -> String {
    match error {
        ExecutionError::LastAttemptError(RequestAttemptError::DbError(kind, _)) => {
            format!("Cassandra: {kind}")
        }
        ExecutionError::EmptyPlan => {
            "No Cassandra nodes available. Check the local datacenter and peer mappings".into()
        }
        ExecutionError::RequestTimeout(_) => {
            "Cassandra request timed out. Check the outcome before retrying".into()
        }
        ExecutionError::UseKeyspaceError(_) => {
            "Failed to switch Cassandra keyspace. Reconnect before continuing".into()
        }
        ExecutionError::SchemaAgreementError(_) | ExecutionError::MetadataError(_) => {
            "Cassandra could not confirm schema agreement. Check the schema before retrying".into()
        }
        _ => "Cassandra request failed. The outcome may be unknown".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::errors::DbError;

    #[test]
    fn configured_consistency_never_silently_falls_back() {
        assert_eq!(consistency(None).unwrap(), Consistency::LocalQuorum);
        assert_eq!(
            consistency(Some("each_quorum")).unwrap(),
            Consistency::EachQuorum
        );
        assert!(consistency(Some("fast")).is_err());
        assert!(serial_consistency(Some("ONE")).is_err());
        assert_eq!(
            serial_consistency(Some("serial")).unwrap(),
            SerialConsistency::Serial
        );
        assert!(compression(Some("gzip")).is_err());
    }

    #[test]
    fn errors_do_not_echo_server_text() {
        let message = query_error(ExecutionError::LastAttemptError(
            RequestAttemptError::DbError(
                DbError::SyntaxError,
                "bad password literal 'secret'".into(),
            ),
        ));
        assert!(message.contains("syntax"));
        assert!(!message.contains("secret"));
    }
}
