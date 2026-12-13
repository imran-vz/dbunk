//! Stateful native TDS and CQL sessions. The registry invalidates live handles
//! during credential, connection and bastion changes. No user statement is retried.
mod cassandra;
mod catalog;
mod edits;
pub mod schema;
pub use edits::{CellChange, CellReview, RowsAction, RowsChange, RowsOutcome, RowsReview};
mod parameters;
pub use parameters::{validate as validate_encrypted_parameters, EncryptedParameter};
mod sql_server;
mod statement;
pub use statement::single_editor_statement;

use super::clickhouse::{
    ClickHouseColumn, ClickHouseRows, ClickHouseTruncation, StatementClassSummary,
};
use super::{bastions, Backend};
use crate::safety::{
    gate,
    policy::{
        assert_permitted, resolve_policy, AuditDisposition, ResolvedSafetyPolicy, SafetyRefusal,
        WriteIntent,
    },
};
use crate::{credentials, storage, ConnectResult, DatabaseEngine, StoredConnection};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex as AsyncMutex};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) fn connect_timeout(connection: &StoredConnection) -> Duration {
    let ms = match connection {
        StoredConnection::SqlServer(c) => c.options.sql_connect_timeout_ms,
        StoredConnection::Cassandra(c) => c.options.cassandra_connect_timeout_ms,
        _ => None,
    };
    ms.map(|n| Duration::from_millis(n.into()))
        .unwrap_or(CONNECT_TIMEOUT)
}

/// Validate both imported profiles and persisted values before dialing.
pub(super) fn validate_sql_transport(
    options: &crate::AdapterOptions,
    tls: bool,
) -> Result<(), String> {
    if options
        .sql_connect_timeout_ms
        .is_some_and(|ms| !(100..=120_000).contains(&ms))
    {
        return Err("SQL Server connect timeout must be 100 to 120000 ms".into());
    }
    if options
        .sql_query_timeout_ms
        .is_some_and(|ms| !(100..=3_600_000).contains(&ms))
    {
        return Err("SQL Server query timeout must be 100 to 3600000 ms".into());
    }
    let maximum = if tls { 16_383 } else { 32_767 };
    if options
        .sql_packet_size
        .is_some_and(|bytes| !(512..=maximum).contains(&bytes))
    {
        return Err(format!(
            "SQL Server packet size must be 512 to {maximum} bytes for this transport"
        ));
    }
    if options.sql_workstation_id.as_deref().is_some_and(|id| {
        id.trim().is_empty() || id.chars().any(char::is_control) || id.encode_utf16().count() > 128
    }) {
        return Err("SQL Server workstation ID must contain 1 to 128 UTF-16 units and no control characters".into());
    }
    Ok(())
}

const QUERY_LIMITS: Limits = Limits {
    max_rows: 10_000,
    max_bytes: 32 * 1024 * 1024,
};

/// Only built inside the backend, never serialized, logged or retained in the UI.
struct Endpoint {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
    tls: bool,
    verify: bool,
    tls_min_version: Option<crate::TlsVersion>,
    tls_max_version: Option<crate::TlsVersion>,
    ca_path: Option<String>,
    client_cert: Option<String>,
    client_key: Option<String>,
    server_name: Option<String>,
    read_only: bool,
    aad_token: bool,
    sql_application_name: Option<String>,
    sql_workstation_id: Option<String>,
    sql_packet_size: Option<u32>,
    sql_connect_timeout_ms: Option<u32>,
    sql_startup: String,
    sql_azure_cli: bool,
    sql_managed_identity: bool,
    sql_strict: bool,
    sql_vault_key: Option<String>,
    sql_vault_tenant: Option<String>,
    sql_vault_identity: Option<String>,
    sql_enclave_hgs: Option<String>,
    sql_keystore: Option<String>,
    sql_keystore_sha256: Option<String>,
    sql_key_alias: Option<String>,
    sql_keystore_password: String,
    sql_kerberos: bool,
    sql_azure_redirect: bool,
    local_dc: Option<String>,
    cassandra_peers: Option<String>,
    cassandra_seeds_only: bool,
    cassandra_bundle: Option<String>,
    cassandra_bundle_sha256: Option<String>,
    cassandra_rack: Option<String>,
    cassandra_page_size: Option<u32>,
    cassandra_keepalive_secs: Option<u32>,
    cassandra_settings: cassandra::Settings,
    consistency: Option<String>,
    serial_consistency: Option<String>,
    compression: Option<String>,
}

impl Endpoint {
    fn from_connection(connection: &StoredConnection) -> Result<Self, String> {
        let (StoredConnection::SqlServer(c) | StoredConnection::Cassandra(c)) = connection else {
            return Err("Choose a SQL Server or Cassandra connection".into());
        };
        let o = &c.options;
        crate::dispatch::transport::validate_versions(o, c.use_tls, c.verify_tls_cert)?;
        if connection.engine() == DatabaseEngine::SqlServer {
            validate_sql_transport(o, c.use_tls)?;
        }
        Ok(Self {
            host: c.host.clone(),
            port: connection.effective_port(),
            user: c.user.clone(),
            password: c.password.clone(),
            database: c.database.clone(),
            tls: c.use_tls,
            verify: c.verify_tls_cert,
            tls_min_version: o.tls_min_version,
            tls_max_version: o.tls_max_version,
            ca_path: o.ca_path.clone(),
            client_cert: o.client_cert.clone(),
            client_key: o.client_key.clone(),
            server_name: o.server_name.clone().or_else(|| {
                o.tunnel_server_name.clone().filter(|_| {
                    connection.engine() == DatabaseEngine::SqlServer
                        || c.use_tls && c.verify_tls_cert
                })
            }),
            read_only: c.read_only,
            aad_token: o.aad_token,
            sql_application_name: o.sql_application_name.clone(),
            sql_workstation_id: o.sql_workstation_id.clone(),
            sql_packet_size: o.sql_packet_size,
            sql_connect_timeout_ms: o.sql_connect_timeout_ms,
            sql_startup: super::session_settings::sql_server(o)?,
            sql_azure_cli: o.sql_azure_cli,
            sql_managed_identity: o.sql_managed_identity,
            sql_strict: o.sql_strict,
            sql_vault_key: o.sql_vault_key.clone(),
            sql_vault_tenant: o.sql_vault_tenant.clone(),
            sql_vault_identity: o.sql_vault_identity.clone(),
            sql_enclave_hgs: o.sql_enclave_hgs.clone(),
            sql_keystore: o.sql_keystore.clone(),
            sql_keystore_sha256: o.sql_keystore_sha256.clone(),
            sql_key_alias: o.sql_key_alias.clone(),
            sql_keystore_password: c.sql_keystore_password.clone(),
            sql_kerberos: o.sql_kerberos,
            sql_azure_redirect: o.sql_azure_redirect,
            local_dc: o.local_dc.clone(),
            cassandra_peers: o.cassandra_peers.clone(),
            cassandra_seeds_only: o.cassandra_seeds_only,
            cassandra_bundle: o.cassandra_bundle.clone(),
            cassandra_bundle_sha256: o.cassandra_bundle_sha256.clone(),
            cassandra_rack: o.cassandra_rack.clone(),
            cassandra_page_size: o.cassandra_page_size,
            cassandra_keepalive_secs: o.cassandra_keepalive_secs,
            cassandra_settings: cassandra::Settings::parse(o)?,
            consistency: o.consistency.clone(),
            serial_consistency: o.serial_consistency.clone(),
            compression: o.compression.clone(),
        })
    }
}

/// Bind saved credentials to the selected file contents. Recompute the
/// digest locally and retain only the path and digest in profile metadata.
pub(super) async fn pin_material(
    form: &mut super::DevelopmentEngineConnection,
) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    if let super::DevelopmentEngineConnection::MySQL(c) = form {
        c.options.mysql_server_key_sha256 = if let Some(path) = c.options.mysql_server_key.clone() {
            let hash = tokio::task::spawn_blocking(move || {
                super::mysql_sessions::configure_server_key(
                    sqlx::mysql::MySqlConnectOptions::new(),
                    &path,
                )
                .map(|(_, digest)| digest)
            })
            .await
            .map_err(|_| "Could not open the MySQL RSA public key")??;
            Some(hash)
        } else {
            None
        };
        return Ok(());
    }
    if let super::DevelopmentEngineConnection::SqlServer(c) = form {
        c.options.sql_keystore_sha256 = if let Some(path) = c.options.sql_keystore.clone() {
            sql_server::validate_key_path(&path)?;
            Some(
                tokio::task::spawn_blocking(move || {
                    let bytes = crate::dispatch::transport::read_pem(&path)?;
                    Ok::<_, String>(format!("{:x}", Sha256::digest(&bytes)))
                })
                .await
                .map_err(|_| "Could not open the SQL Server keystore")??,
            )
        } else {
            None
        };
        return Ok(());
    }
    let super::DevelopmentEngineConnection::Cassandra(c) = form else {
        return Ok(());
    };
    let Some(path) = c.options.cassandra_bundle.clone() else {
        c.options.cassandra_bundle_sha256 = None;
        return Ok(());
    };
    if path.len() > 4096
        || !std::path::Path::new(&path).is_absolute()
        || path.chars().any(char::is_control)
    {
        return Err("Choose a local Cassandra secure connect bundle by absolute path".into());
    }
    let hash = tokio::task::spawn_blocking(move || {
        let bytes = cassandra::read_bundle(&path)?;
        Ok::<_, String>(format!("{:x}", Sha256::digest(&bytes)))
    })
    .await
    .map_err(|_| "Could not read the Cassandra bundle")??;
    c.options.cassandra_bundle_sha256 = Some(hash);
    Ok(())
}

pub(super) fn validate(connection: &StoredConnection) -> Result<(), String> {
    let endpoint = Endpoint::from_connection(connection)?;
    if connection.engine() == DatabaseEngine::SqlServer {
        if endpoint.host.contains('\\')
            && connection.ssh_tunnel().is_some_and(|route| route.enabled)
        {
            return Err(
                "Use the SQL Server TCP port instead of instance discovery over SSH".into(),
            );
        }
        if ((endpoint.sql_keystore.is_some() && endpoint.aad_token)
            || endpoint.sql_vault_key.is_some()
            || endpoint.sql_managed_identity
            || endpoint.sql_azure_cli
            || endpoint.sql_kerberos
            || endpoint.sql_azure_redirect)
            && connection.ssh_tunnel().is_some_and(|t| t.enabled)
        {
            return Err(
                "Use a direct connection for Kerberos, Azure sign-in, Key Vault or redirection"
                    .into(),
            );
        }
        sql_server::validate(&endpoint)
    } else {
        if endpoint.cassandra_bundle.is_some()
            && connection.ssh_tunnel().is_some_and(|route| route.enabled)
        {
            return Err("Cassandra secure connect bundles require a direct connection".into());
        }
        if connection.ssh_tunnel().is_some_and(|route| route.enabled)
            && (!endpoint.cassandra_seeds_only
                || endpoint.cassandra_peers.is_some()
                || rustls_pki_types::ServerName::try_from(endpoint.host.as_str()).is_err())
        {
            return Err("Cassandra over SSH requires Contact points only, one hostname or IP, a separate port and no peer mappings".into());
        }
        cassandra::validate(&endpoint)
    }
}

#[derive(Clone, Copy)]
struct Limits {
    max_rows: usize,
    max_bytes: usize,
}

#[derive(Debug, Default)]
struct Rows {
    columns: Vec<(String, String)>,
    rows: Vec<Vec<Option<String>>>,
    additional: Vec<Rows>,
    bytes: usize,
    truncated: bool,
    affected: Option<u64>,
    runtime_ms: u64,
}

impl Rows {
    fn new(columns: Vec<(String, String)>) -> Self {
        let bytes = columns
            .iter()
            .map(|(name, ty)| name.len() + ty.len() + std::mem::size_of::<(String, String)>())
            .sum();
        Self {
            columns,
            bytes,
            ..Self::default()
        }
    }

    fn push(&mut self, row: Vec<Option<String>>, limits: Limits) -> bool {
        let bytes = std::mem::size_of_val(&row)
            + std::mem::size_of_val(row.as_slice())
            + row.iter().flatten().map(String::len).sum::<usize>();
        if self.rows.len() >= limits.max_rows || bytes > limits.max_bytes.saturating_sub(self.bytes)
        {
            self.truncated = true;
            return false;
        }
        self.bytes += bytes;
        self.rows.push(row);
        true
    }

    fn into_grid(self) -> ClickHouseRows {
        ClickHouseRows {
            columns: self
                .columns
                .into_iter()
                .map(|(name, type_name)| ClickHouseColumn { name, type_name })
                .collect(),
            truncated: self
                .truncated
                .then_some(if self.rows.len() >= QUERY_LIMITS.max_rows {
                    ClickHouseTruncation::Rows
                } else {
                    ClickHouseTruncation::Bytes
                }),
            rows: self.rows,
            runtime_ms: self.runtime_ms,
            written_rows: self.affected,
            approximate_order: false,
        }
    }
}

enum Request {
    Export(super::table_stream::Sink),
    Query,
    User(Option<Review>, Vec<EncryptedParameter>),
    Metadata,
    Page { offset: u64, limit: usize },
}

enum Client {
    SqlServer(sql_server::Client),
    Cassandra(Box<cassandra::Client>),
}

impl Client {
    async fn connect(connection: &StoredConnection) -> Result<Self, String> {
        let endpoint = Endpoint::from_connection(connection)?;
        if connection.engine() == DatabaseEngine::SqlServer {
            Ok(Self::SqlServer(
                sql_server::Client::connect(&endpoint).await?,
            ))
        } else {
            Ok(Self::Cassandra(Box::new(
                cassandra::Client::connect(&endpoint).await?,
            )))
        }
    }

    async fn run(&mut self, sql: &str, limits: Limits, request: Request) -> Result<Rows, String> {
        match (self, request) {
            (client, Request::Export(sink)) => {
                match client {
                    Self::SqlServer(client) => client.export_table(sql, sink).await?,
                    Self::Cassandra(client) => client.export_table(sql, sink).await?,
                }
                Ok(Rows::default())
            }
            (Self::SqlServer(client), Request::User(_, params)) if !params.is_empty() => {
                client.execute_encrypted(sql, &params, limits, None).await
            }
            (Self::SqlServer(client), Request::User(..)) => client.script(sql, limits).await,
            (Self::SqlServer(client), _) => client.query(sql, limits).await,
            (Self::Cassandra(client), Request::Metadata) => client.catalog(sql, limits).await,
            (Self::Cassandra(client), Request::Page { offset, limit }) => {
                client.browse(sql, offset, limit).await
            }
            (Self::Cassandra(client), Request::Query | Request::User(..)) => {
                client.query(sql, limits).await
            }
        }
    }
}

async fn connect(connection: &StoredConnection) -> Result<Client, String> {
    let mut client = Client::connect(connection).await?;
    let limits = Limits {
        max_rows: 1,
        max_bytes: 4096,
    };
    let rows = match &mut client {
        Client::SqlServer(c) => c.query("SELECT 1", limits).await?,
        Client::Cassandra(c) => {
            c.catalog("SELECT release_version FROM system.local", limits)
                .await?
        }
    };
    if rows.rows.len() != 1 || rows.truncated {
        return Err("Unexpected connection test response".into());
    }
    Ok(client)
}

pub(crate) async fn ping(connection: &StoredConnection) -> Result<ConnectResult, String> {
    let start = Instant::now();
    tokio::time::timeout(connect_timeout(connection), connect(connection))
        .await
        .map_err(|_| "Connection timed out")??;
    Ok(ConnectResult {
        latency_ms: start.elapsed().as_millis() as u64,
        redis_capabilities: None,
    })
}

#[derive(Default)]
pub(super) struct Registry(Mutex<Vec<Weak<Session>>>);

impl Registry {
    fn register(&self, session: &Arc<Session>) {
        let mut sessions = self.0.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|weak| weak.strong_count() > 0);
        sessions.push(Arc::downgrade(session));
    }

    pub(super) fn retire(&self, id: Option<&str>) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|weak| {
                let Some(session) = weak.upgrade() else {
                    return false;
                };
                if id.is_some_and(|id| id != session.id) {
                    return true;
                }
                session.invalidate();
                false
            });
    }
}

/// A review is tied to the exact source and the current state of the shared
/// session. A query in another tab can change database, role or transaction.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Review {
    generation: uuid::Uuid,
    digest: [u8; 32],
}

impl Review {
    fn new(generation: uuid::Uuid, sql: &str) -> Self {
        Self {
            generation,
            digest: Sha256::digest(sql.as_bytes()).into(),
        }
    }
}

struct Socket {
    generation: uuid::Uuid,
    client: Client,
    _route: Route,
}

struct Route(Option<bastions::ProbeRoute>, tokio::runtime::Handle);
impl Drop for Route {
    fn drop(&mut self) {
        if let Some(route) = self.0.take() {
            self.1.spawn_blocking(move || drop(route));
        }
    }
}

struct Session {
    always_encrypted: bool,
    command_timeout: Option<Duration>,
    id: String,
    engine: DatabaseEngine,
    pool: sqlx::SqlitePool,
    policy: ResolvedSafetyPolicy,
    socket: AsyncMutex<Option<Socket>>,
    closed: watch::Sender<bool>,
    running: Mutex<Option<(String, watch::Sender<bool>)>>,
}

impl Session {
    fn command_deadline(&self) -> Option<tokio::time::Instant> {
        self.command_timeout
            .map(|duration| tokio::time::Instant::now() + duration)
    }

    // Queueing and execution spend the same budget. Expiry while waiting for
    // the mutex must leave the previous owner and its session untouched.
    async fn acquire(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Socket>>, String> {
        if let Some(deadline) = deadline {
            return match tokio::time::timeout_at(deadline, self.socket.lock()).await {
                Ok(slot) if tokio::time::Instant::now() < deadline => Ok(slot),
                _ => Err(
                    "SQL Server request timed out waiting for this session. Nothing was sent"
                        .into(),
                ),
            };
        }
        Ok(self.socket.lock().await)
    }

    fn invalidate(&self) {
        self.closed.send_replace(true);
        if let Ok(mut socket) = self.socket.try_lock() {
            socket.take();
        }
    }
}

#[derive(Clone)]
pub struct RemoteSession(Arc<Session>);

pub enum QueryOutcome<R = Review> {
    Results(Vec<ClickHouseRows>),
    NeedsConfirmation(Vec<StatementClassSummary>, R),
}

impl Backend {
    pub async fn open_remote_session(&self, id: String) -> Result<RemoteSession, String> {
        let authority = self.development()?;
        let inner = self.0.clone();
        let started = tokio::time::Instant::now();
        let (send_budget, budget) = tokio::sync::oneshot::channel();
        let open = self.development_call(move |state| async move {
            Ok(async {
                let _guard = credentials::mutation_guard(&state.credentials).await;
                let (mut connection, valid) =
                    storage::read_native_connection_by_id(&state.pool, &id)
                        .await?
                        .ok_or("Connection no longer exists")?;
                if !valid || !authority.permits(&connection) {
                    return Err("Unsupported connection settings".to_owned());
                }
                validate(&connection)?;
                let deadline = started + connect_timeout(&connection);
                send_budget
                    .send(deadline)
                    .map_err(|_| "Connection timed out")?;
                let command_timeout = match &connection {
                    StoredConnection::SqlServer(c) => c
                        .options
                        .sql_query_timeout_ms
                        .map(|ms| Duration::from_millis(ms.into())),
                    _ => None,
                };
                if !credentials::onboarding_completed(&state.pool).await? {
                    return Err("Configure credential storage first".into());
                }
                let mode = crate::app::current_credential_mode(&state).await?;
                let secrets = credentials::read_all_cached(&state.credentials, mode).await?;
                connection.set_password(secrets.get(&id).cloned().unwrap_or_default());
                credentials::hydrate_keystore(&mut connection, &secrets);
                let session = Arc::new(Session {
                    always_encrypted: matches!(&connection, StoredConnection::SqlServer(c)
                        if c.options.sql_keystore.is_some() || c.options.sql_vault_key.is_some()),
                    id,
                    command_timeout,
                    engine: connection.engine(),
                    pool: state.pool.clone(),
                    policy: resolve_policy(connection.policy()),
                    socket: AsyncMutex::new(None),
                    closed: watch::channel(false).0,
                    running: Mutex::new(None),
                });
                inner.remote.register(&session);
                drop(_guard);
                if tokio::time::Instant::now() >= deadline {
                    return Err("Connection timed out".into());
                }
                let route = bastions::route_probe(&state, connection, deadline);
                let (route, connection) = tokio::time::timeout_at(deadline, route)
                    .await
                    .map_err(|_| "Connection timed out")?
                    .map_err(|_| "SSH route could not be opened")?;
                let route = Route(Some(route), tokio::runtime::Handle::current());
                Ok((session, route, connection))
            }
            .await)
        });
        // The gate covers credential and SSH route setup. Until the profile
        // is known use the normal admission bound, then share its absolute
        // deadline between the route and the database login outside the gate.
        tokio::pin!(open);
        let (session, route, connection) = tokio::select! {
            biased;
            result = &mut open => result,
            Ok(deadline) = budget => tokio::time::timeout_at(deadline, open)
                .await.map_err(|_| "Connection timed out")?,
            _ = tokio::time::sleep_until(started + CONNECT_TIMEOUT) => return Err("Connection timed out".into()),
        }.map_err(|_| "Backend is closing")??;
        let mut closed = session.closed.subscribe();
        if *closed.borrow() {
            return Err("Connection changed during setup".into());
        }
        let deadline = started + connect_timeout(&connection);
        if deadline <= tokio::time::Instant::now() {
            return Err("Connection timed out".into());
        }
        let client = tokio::select! {
            _ = closed.changed()=>return Err("Connection changed during setup".into()),
            connected=tokio::time::timeout_at(deadline,connect(&connection))=>connected.map_err(|_|"Connection timed out")??,
        };
        let mut socket = session.socket.lock().await;
        if *closed.borrow() || self.0.closing.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Connection changed during setup".into());
        }
        *socket = Some(Socket {
            generation: uuid::Uuid::new_v4(),
            client,
            _route: route,
        });
        drop(socket);
        Ok(RemoteSession(session))
    }
}

/// Hold the socket outside the shared slot while a request is in flight.
/// Dropping the future mid-packet discards the socket, never reuses it.
struct InFlight<'a> {
    session: &'a Session,
    socket: Option<Socket>,
    slot: tokio::sync::MutexGuard<'a, Option<Socket>>,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.session
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if self.socket.is_some() {
            self.session.invalidate();
        }
    }
}

impl RemoteSession {
    pub(in crate::backend) fn engine(&self) -> DatabaseEngine {
        self.0.engine
    }
    pub fn engine_name(&self) -> &'static str {
        self.0.engine.as_str()
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn read_only(&self) -> bool {
        self.0.policy.read_only
    }
    pub fn is_closed(&self) -> bool {
        *self.0.closed.borrow()
    }

    pub async fn close(&self) {
        self.0.invalidate();
        self.0.socket.lock().await.take();
    }

    pub fn cancel(&self, id: &str) {
        let running = self.0.running.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((active, signal)) = running.as_ref() {
            if active == id {
                signal.send_replace(true);
            }
        }
    }

    async fn run(
        &self,
        sql: &str,
        limits: Limits,
        id: &str,
        request: Request,
    ) -> Result<Rows, String> {
        let started = Instant::now();
        let mut closed = self.0.closed.subscribe();
        let deadline = self.0.command_deadline();
        let mut slot = self.0.acquire(deadline).await?;
        if *closed.borrow() {
            return Err("Session closed. Reconnect to continue".into());
        }
        if let Request::User(review, params) = &request {
            let socket = slot.as_mut().ok_or("Session is unavailable")?;
            if review.is_some_and(|review| review != Review::bound(socket.generation, sql, params))
            {
                return Err("Statement or session changed. Run again to review.".into());
            }
            socket.generation = uuid::Uuid::new_v4();
        }
        let socket = slot.take().ok_or("Session is unavailable")?;
        let mut flight = InFlight {
            session: &self.0,
            socket: Some(socket),
            slot,
        };
        let (signal, mut stop) = watch::channel(false);
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) = Some((id.into(), signal));
        let socket = flight
            .socket
            .as_mut()
            .expect("the request owns this socket");
        let timeout = if matches!(request, Request::Export(_)) {
            Duration::from_secs(3600)
        } else if matches!(request, Request::Query | Request::User(..)) {
            Duration::from_secs(300)
        } else if let Client::Cassandra(client) = &socket.client {
            client.catalog_budget()
        } else {
            Duration::from_secs(30)
        };
        let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + timeout);
        let result = tokio::select! {
            biased;
            _=closed.changed()=>return Err("Session closed during request".into()),
            _=stop.changed()=>return Err("Stopped waiting. The server may still be running the statement".into()),
            result=tokio::time::timeout_at(deadline,socket.client.run(sql,limits,request))=>
                result.map_err(|_|"Request timed out. Check the outcome before retrying")?,
        };
        let reusable = match &socket.client {
            Client::SqlServer(c) => !c.is_closed(),
            Client::Cassandra(_) => true,
        };
        if reusable && !self.is_closed() {
            *flight.slot = flight.socket.take();
        }
        let mut rows = result?;
        rows.runtime_ms = started.elapsed().as_millis() as u64;
        Ok(rows)
    }

    /// Stream one generated SELECT on the same serialized session. Nothing
    /// can change the active database between the query and its final row.
    pub async fn export_table(
        &self,
        database: &str,
        table: &str,
        sink: super::table_stream::Sink,
    ) -> Result<(), String> {
        catalog::check_names(database, table)?;
        let sql = if self.engine() == DatabaseEngine::SqlServer {
            format!(
                "SELECT * FROM {}.{}",
                catalog::bracket(database),
                catalog::bracket(table)
            )
        } else {
            catalog::cql_page(database, table, None)?
        };
        self.run(
            &sql,
            QUERY_LIMITS,
            &uuid::Uuid::new_v4().to_string(),
            Request::Export(sink),
        )
        .await
        .map(|_| ())
    }

    async fn read(&self, sql: &str, limits: Limits, id: &str) -> Result<Rows, String> {
        self.run(sql, limits, id, Request::Query).await
    }

    async fn browse_cql(
        &self,
        sql: &str,
        offset: u64,
        limit: usize,
        query_id: &str,
    ) -> Result<Rows, String> {
        self.run(sql, QUERY_LIMITS, query_id, Request::Page { offset, limit })
            .await
    }

    async fn metadata(&self, sql: &str, limits: Limits, id: &str) -> Result<Rows, String> {
        self.run(sql, limits, id, Request::Metadata).await
    }

    pub async fn query(
        &self,
        sql: &str,
        review: Option<Review>,
        id: &str,
    ) -> Result<QueryOutcome, String> {
        self.query_inner(sql, Vec::new(), review, id).await
    }

    pub fn always_encrypted(&self) -> bool {
        self.0.always_encrypted
    }

    pub async fn query_encrypted(
        &self,
        sql: &str,
        parameters: Vec<EncryptedParameter>,
        review: Option<Review>,
        id: &str,
    ) -> Result<QueryOutcome, String> {
        if !self.always_encrypted() {
            return Err("Open an Always Encrypted connection first".into());
        }
        parameters::validate(sql, &parameters)?;
        self.query_inner(sql, parameters, review, id).await
    }

    async fn query_inner(
        &self,
        sql: &str,
        params: Vec<EncryptedParameter>,
        review: Option<Review>,
        id: &str,
    ) -> Result<QueryOutcome, String> {
        let classes = statement::classify(self.engine(), sql)?;
        let read_only = matches!(
            classes.as_slice(),
            [crate::postgres::sql_class::StatementClass::Read]
        );
        let intent = WriteIntent::Statement { classes };
        let auth = match assert_permitted(&self.0.policy, &intent, review.is_some()) {
            Err(SafetyRefusal::Blocked { reason, .. }) => return Err(reason.into()),
            Err(SafetyRefusal::NeedsConfirmation { statements }) => {
                let slot = self.0.acquire(self.0.command_deadline()).await?;
                let socket = slot
                    .as_ref()
                    .ok_or("Session closed. Reconnect to continue")?;
                return Ok(QueryOutcome::NeedsConfirmation(
                    statements,
                    Review::bound(socket.generation, sql, &params),
                ));
            }
            Ok(auth) => auth,
        };
        let mut rows = self
            .run(sql, QUERY_LIMITS, id, Request::User(review, params))
            .await?;
        if rows.truncated && self.is_closed() && !read_only {
            return Err(
                "Incomplete SQL Server response. Check the outcome before retrying.".into(),
            );
        }
        if auth.audit_disposition() == AuditDisposition::RequiredAfterSuccess {
            let command = if self.engine() == DatabaseEngine::SqlServer {
                "sql_server_query"
            } else {
                "cassandra_query"
            };
            gate::record_override(&self.0.pool, &self.0.id, command, &intent).await;
        }
        let additional = std::mem::take(&mut rows.additional);
        Ok(QueryOutcome::Results(
            std::iter::once(rows)
                .chain(additional)
                .map(Rows::into_grid)
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_transport_limits_depend_on_the_transport_and_count_utf16_units() {
        let mut options = crate::AdapterOptions {
            sql_connect_timeout_ms: Some(120_000),
            sql_query_timeout_ms: Some(3_600_000),
            sql_packet_size: Some(16_383),
            sql_workstation_id: Some("🌍".repeat(64)),
            ..Default::default()
        };
        validate_sql_transport(&options, true).unwrap();
        options.sql_packet_size = Some(16_384);
        assert!(validate_sql_transport(&options, true).is_err());
        options.sql_packet_size = Some(32_767);
        validate_sql_transport(&options, false).unwrap();
        for bytes in [511, 32_768, u32::MAX] {
            options.sql_packet_size = Some(bytes);
            assert!(validate_sql_transport(&options, false).is_err());
        }
        options.sql_packet_size = Some(512);
        for name in [" ".into(), "bad\nvalue".into(), "🌍".repeat(65)] {
            options.sql_workstation_id = Some(name);
            assert!(validate_sql_transport(&options, false).is_err());
        }
        options.sql_workstation_id = None;
        for (connect, query) in [(99, 100), (100, 99), (120_001, 100), (100, 3_600_001)] {
            options.sql_connect_timeout_ms = Some(connect);
            options.sql_query_timeout_ms = Some(query);
            assert!(validate_sql_transport(&options, true).is_err());
        }
    }

    #[tokio::test]
    async fn queued_sql_timeout_leaves_the_active_request_alone() {
        let (signal, stop) = watch::channel(false);
        let session = RemoteSession(Arc::new(Session {
            id: "fixture".into(),
            always_encrypted: false,
            command_timeout: Some(Duration::from_millis(5)),
            engine: DatabaseEngine::SqlServer,
            policy: Default::default(),
            pool: sqlx::SqlitePool::connect_lazy("sqlite::memory:").unwrap(),
            socket: AsyncMutex::new(None),
            running: Mutex::new(Some(("first".into(), signal))),
            closed: watch::channel(false).0,
        }));
        let active = session.0.socket.lock().await;
        let error = session
            .read("SELECT 1", QUERY_LIMITS, "second")
            .await
            .unwrap_err();
        assert!(error.contains("Nothing was sent"));
        assert!(!session.is_closed());
        assert!(!*stop.borrow());
        session.cancel("first");
        assert!(*stop.borrow());
        drop(active);
    }

    #[test]
    fn review_cannot_move_between_statements_or_session_states() {
        let generation = uuid::Uuid::new_v4();
        let review = Review::new(generation, "DELETE FROM t");
        assert!(review != Review::new(generation, "DELETE FROM u"));
        assert!(review != Review::new(uuid::Uuid::new_v4(), "DELETE FROM t"));
    }

    #[test]
    fn rows_charge_null_slots_and_never_retain_a_partial_row() {
        let mut rows = Rows::new(vec![("id".into(), "int".into())]);
        let limits = Limits {
            max_rows: 2,
            max_bytes: rows.bytes
                + std::mem::size_of::<Vec<Option<String>>>()
                + std::mem::size_of::<Option<String>>(),
        };
        assert!(rows.push(vec![None], limits));
        assert!(!rows.push(vec![Some("7".into())], limits));
        assert_eq!(rows.rows, vec![vec![None]]);
        assert!(rows.truncated);
    }
}
