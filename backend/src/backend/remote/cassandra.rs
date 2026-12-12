//! A cluster-aware CQL session. The remote session owns timeouts and cancellation.
//! Fetch one page at a time so stopping a query also stops page requests.
mod tls;
mod values;

use super::{Endpoint, Limits, Rows};
use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session::Session;
use scylla::client::session_builder::SessionBuilder;
use scylla::client::PoolSize;
use scylla::deserialize::row::ColumnIterator;
use scylla::errors::{ExecutionError, NewSessionError, RequestAttemptError};
use scylla::frame::Compression;
use scylla::policies::retry::FallthroughRetryPolicy;
use scylla::response::PagingState;
use scylla::statement::unprepared::Statement;
use scylla::statement::{Consistency, SerialConsistency};
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::sync::Arc;

pub(super) struct Client {
    session: Session,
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
    tls::contact_points(&endpoint.host, endpoint.port)?;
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
    Ok(())
}

impl Client {
    pub(super) async fn connect(endpoint: &Endpoint) -> Result<Self, String> {
        validate(endpoint)?;
        let (addresses, config) = tls::resolve(endpoint).await?;
        let profile = ExecutionProfile::builder()
            .consistency(consistency(endpoint.consistency.as_deref())?)
            .serial_consistency(Some(serial_consistency(
                endpoint.serial_consistency.as_deref(),
            )?))
            .retry_policy(Arc::new(FallthroughRetryPolicy))
            .request_timeout(None)
            .build();
        let mut builder = SessionBuilder::new()
            .known_nodes_addr(addresses)
            .default_execution_profile_handle(profile.into_handle())
            .driver_config_reporting(false)
            .pool_size(PoolSize::PerHost(NonZeroUsize::MIN))
            .fetch_schema_metadata(false)
            .tls_context(config)
            .compression(compression(endpoint.compression.as_deref())?);
        if !endpoint.user.is_empty() {
            builder = builder.user(&endpoint.user, &endpoint.password);
        }
        if let Some(dc) = &endpoint.local_dc {
            builder = builder.prefer_datacenter(dc.clone());
        }
        if !endpoint.database.is_empty() {
            builder = builder.use_keyspace(endpoint.database.clone(), true);
        }
        let session = builder.build().await.map_err(|error| match error {
            NewSessionError::UseKeyspaceError(_) => "Cassandra could not select that keyspace",
            _ => "Cassandra connection failed. Check contact points, TLS, credentials and cluster access",
        })?;
        Ok(Self { session })
    }

    /// System metadata uses a read consistency even for write-only profiles.
    pub(super) async fn catalog(&mut self, sql: &str, limits: Limits) -> Result<Rows, String> {
        let mut statement = Statement::new(sql);
        statement.set_consistency(Consistency::One);
        self.execute(statement, limits).await
    }

    pub(super) async fn query(&mut self, sql: &str, limits: Limits) -> Result<Rows, String> {
        self.execute(Statement::new(sql), limits).await
    }

    async fn execute(&self, mut statement: Statement, limits: Limits) -> Result<Rows, String> {
        statement.set_page_size(limits.max_rows.saturating_add(1).min(128) as i32);
        let mut state = PagingState::start();
        let mut rows = Rows::new(Vec::new());
        loop {
            let (result, next) = self
                .session
                .query_single_page(statement.clone(), (), state.clone())
                .await
                .map_err(query_error)?;
            if !result.is_rows() {
                if state != PagingState::start() || !next.finished() {
                    return Err("Cassandra returned an unexpected response while paging".into());
                }
                // DDL and non-conditional DML have no server-supplied affected count.
                return Ok(rows);
            }
            let page = result
                .into_rows_result()
                .map_err(|_| "Invalid Cassandra result metadata")?;
            let columns = page
                .column_specs()
                .iter()
                .map(|spec| (spec.name().to_owned(), spec.typ().to_string()))
                .collect::<Vec<_>>();
            if state == PagingState::start() {
                let first = Rows::new(columns);
                if first.bytes > limits.max_bytes {
                    rows.truncated = true;
                    return Ok(rows);
                }
                rows = first;
            } else if rows.columns != columns {
                return Err("Cassandra result columns changed between pages".into());
            }
            let records = page
                .rows::<ColumnIterator>()
                .map_err(|_| "Invalid Cassandra result types")?;
            for record in records {
                if rows.rows.len() >= limits.max_rows {
                    rows.truncated = true;
                    return Ok(rows);
                }
                let record = record.map_err(|_| "Invalid Cassandra result row")?;
                let Some(values) =
                    values::decode(record, limits.max_bytes.saturating_sub(rows.bytes))?
                else {
                    rows.truncated = true;
                    return Ok(rows);
                };
                if !rows.push(values, limits) {
                    return Ok(rows);
                }
            }
            match next.into_paging_control_flow() {
                ControlFlow::Break(()) => return Ok(rows),
                ControlFlow::Continue(cursor) if cursor == state => {
                    return Err("Cassandra repeated the previous paging state".into());
                }
                ControlFlow::Continue(cursor) => state = cursor,
            }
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
            "No Cassandra nodes available. Check the local datacenter".into()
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
