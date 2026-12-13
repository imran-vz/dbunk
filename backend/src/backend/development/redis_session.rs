//! Plan 031 step 4: owned native Redis sessions.
//!
//! A session owns two dedicated connections per primary under one deadline:
//! a console lane that keeps the user's `SELECT`/`MULTI` state, and a browse
//! lane for the keyspace tree and key inspector. Only verified cluster
//! redirects or Sentinel discovery can change routing. An unanswered command
//! latches the session as lost until the host opens another. Pages, replies
//! and inspected values are bounded here, before they cross to the host.
use super::*;
use crate::redis::key_inspector::{
    self, FetchHashPayload, FetchListPayload, FetchSetPayload, FetchSortedSetPayload,
    FetchStreamPayload, HashMode, KeyPayload, SetMode, ZsetMode,
};
use crate::redis::topology::{
    self,
    cluster::{self, routing},
};
#[path = "redis_session_cluster.rs"]
mod cluster_session;
#[path = "redis_session_entry.rs"]
mod entry;
#[path = "redis_session_page.rs"]
mod page;
#[path = "redis_session_transaction.rs"]
mod transaction;
pub use entry::RedisEntryReview;
pub use page::RedisKeyPage;
#[path = "redis_session_json.rs"]
mod json;
pub use json::{RedisJsonDocument, RedisJsonReview};
#[path = "redis_session_sample.rs"]
mod sample;
pub use sample::RedisSampleReview;
#[path = "redis_session_module.rs"]
mod module_edit;
pub use module_edit::{RedisModuleEdit, RedisModuleReview};
#[path = "redis_session_scatter.rs"]
mod scatter;
#[path = "redis_session_search.rs"]
mod search;
#[path = "redis_session_sentinel.rs"]
mod sentinel_session;
use crate::redis::value::SerializedValue;
use crate::redis::{cli, connection as redis_connection, console_policy};
use crate::RedisStoredConnection;
use cluster_session::{Attempt, Console};
use redis::aio::MultiplexedConnection;
use std::time::Duration;

/// Opening resolves credentials, the SSH route and both connections.
pub const REDIS_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
/// Every command; an unanswered one latches the session as lost.
pub const REDIS_COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// `COUNT` hint for one SCAN call.
pub const REDIS_SCAN_COUNT: u32 = 200;
/// SCAN calls per page; sparse keyspaces may return empty batches.
pub const REDIS_SCAN_CALLS: usize = 8;
/// Names returned by one page, whatever the server's batch sizes.
pub const REDIS_PAGE_KEYS: usize = 1_000;
/// The saved database and the console's SELECT index are both u8.
pub const REDIS_MAX_DATABASES: u16 = 256;
/// Console input bounds.
pub const REDIS_COMMAND_BYTES: usize = 64 * 1024;
pub const REDIS_COMMAND_TOKENS: usize = 1_024;
/// Reply budget shared by the console and the inspector.
pub const REDIS_REPLY_NODES: usize = 2_000;
pub const REDIS_REPLY_BYTES: usize = 256 * 1024;
/// Elements fetched for one inspected collection.
pub const REDIS_INSPECT_ITEMS: u32 = 200;
/// Byte limit for each page of an inspected string.
pub const REDIS_INSPECT_STRING_BYTES: u32 = 64 * 1024;
/// Whole-value console reads (`GET`, `MGET`, …) are refused above this many
/// bytes, measured with `STRLEN` first. A reply is fully allocated before it
/// can be bounded, so the check has to happen before the read.
pub const REDIS_CONSOLE_STRING_BYTES: u64 = 1024 * 1024;
/// Whole-collection console reads (`LRANGE k 0 -1`, `HGETALL`, `SMEMBERS`,
/// full `ZRANGE`/`XRANGE`, …) are refused above this many elements,
/// measured with `LLEN`/`HLEN`/`SCARD`/`ZCARD`/`XLEN` first.
pub const REDIS_CONSOLE_ELEMENTS: u64 = 10_000;
/// `KEYS` is refused when the database holds more keys than this (`DBSIZE`).
pub const REDIS_CONSOLE_KEYS: u64 = 10_000;
const PATTERN_BYTES: usize = 1_024;

/// A bounded Redis reply. Strings are UTF-8 text or `0x` hex.
#[derive(Debug, Clone, PartialEq)]
pub enum RedisValue {
    Nil,
    Int(i64),
    Status(String),
    Text(String),
    /// Bytes that are not printable text, as `0x`-prefixed hex.
    Bytes(String),
    Error(String),
    Array(Vec<RedisValue>),
    /// Elements dropped by the reply budget.
    Omitted(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisSessionError {
    /// The session can no longer be used; open a new one.
    Lost(String),
    /// This operation failed; the session stays usable.
    Failed(String),
}

impl std::fmt::Display for RedisSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisDatabase {
    pub index: u8,
    /// Exact key total from `INFO keyspace`.
    pub keys: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisOverview {
    /// An ordinary connection to one cluster node sees only that node.
    pub cluster_node: bool,
    /// Present when key operations and scans cover the full slot map.
    pub cluster_primaries: Option<usize>,
    pub databases: Vec<RedisDatabase>,
    pub default_db: u8,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisKey {
    /// Raw key bytes; may not be UTF-8.
    pub name: Vec<u8>,
    /// `TYPE` reply (`string`, `hash`, …, or `none` when it vanished).
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisScanPage {
    pub keys: Vec<RedisKey>,
    /// `None` when every selected primary has returned cursor zero.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedisConsoleOutcome {
    Reply {
        value: RedisValue,
        truncated: bool,
        elapsed_ms: u64,
        /// Console database after the command (tracks `SELECT`).
        db: u8,
    },
    /// Run again with `confirmed` to proceed.
    NeedsConfirmation {
        command: String,
        reason: String,
    },
    Refused {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedisKeyValue {
    Missing,
    String {
        value: RedisValue,
        total_bytes: u64,
    },
    Hash(Vec<(RedisValue, RedisValue)>),
    List(Vec<RedisValue>),
    Set(Vec<RedisValue>),
    SortedSet(Vec<(RedisValue, f64)>),
    Stream(Vec<(String, Vec<(RedisValue, RedisValue)>)>),
    /// Module statistics, or timestamp/value pairs newest first.
    Module(Vec<(RedisValue, RedisValue)>),
    Json(RedisJsonDocument),
    Unsupported(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RedisKeyInspection {
    pub next_page: Option<RedisKeyPage>,
    /// An oversized item on this page had to be shortened.
    pub page_cut: bool,
    /// Starting byte for a string or zero-based row offset for collections.
    pub offset: usize,
    // The public rows are display values. Reviews bind only to this immutable
    // database, epoch, key and module snapshot captured on the browse lane.
    entries: Option<std::sync::Arc<entry::Snapshot>>,
    series: Option<std::sync::Arc<sample::Snapshot>>,
    module: Option<std::sync::Arc<module_edit::Snapshot>>,
    pub kind: String,
    /// `-1` = no expiry, `-2` = missing.
    pub ttl_seconds: i64,
    pub encoding: Option<String>,
    /// Collection length, or string length in bytes.
    pub length: Option<u64>,
    pub value: RedisKeyValue,
    /// More rows are available, or the inspector cut an oversized value.
    pub truncated: bool,
}

struct Lane {
    connection: MultiplexedConnection,
    db: u8,
    _driver: Option<crate::redis::client::Driver>,
}

impl Lane {
    fn new((connection, driver): topology::Socket, db: u8) -> Self {
        Self {
            connection,
            _driver: driver,
            db,
        }
    }
}

/// Policy resolved from the stored connection when the session opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedisPolicy {
    pub read_only: bool,
    /// Writes need an explicit confirmation (staging/production or a
    /// protected safe mode).
    pub confirm_writes: bool,
}

/// Defaults preserve the shorter Sentinel ROLE guard. A configured command
/// deadline applies there too, including when a replacement takes over.
#[derive(Clone, Copy)]
struct Timeouts {
    open: Duration,
    command: Duration,
    role: Duration,
}

impl Timeouts {
    fn for_connection(connection: &RedisStoredConnection) -> Self {
        let command = redis_connection::command_timeout(connection);
        Self {
            open: redis_connection::open_timeout(connection).unwrap_or(REDIS_OPEN_TIMEOUT),
            command: command.unwrap_or(REDIS_COMMAND_TIMEOUT),
            role: command.unwrap_or(Duration::from_secs(3)),
        }
    }

    fn message(self) -> String {
        format!(
            "Redis did not answer within {} ms. The session was closed",
            self.command.as_millis()
        )
    }
}

pub struct RedisSession {
    timeouts: Timeouts,
    connection_id: String,
    policy: RedisPolicy,
    default_db: u8,
    // Cluster discovery and Sentinel monitoring use separate credentials
    // and verification paths. Direct sessions retain neither.
    cluster_seed: Option<RedisStoredConnection>,
    sentinel: bool,
    active: tokio::sync::RwLock<Connections>,
    _route: Option<crate::backend::bastions::ProbeRoute>,
}

struct Connections {
    timeouts: Timeouts,
    connection_id: String,
    policy: RedisPolicy,
    default_db: u8,
    epoch: uuid::Uuid,
    stale: std::sync::atomic::AtomicBool,
    routes: Option<cluster::Routes>,
    sentinel: Option<topology::Sentinel>,
    console: tokio::sync::Mutex<Console>,
    browse: Vec<tokio::sync::Mutex<Lane>>,
    lost: std::sync::Mutex<Option<String>>,
}

impl Backend {
    /// Opens one owned Redis session for a saved connection. Credentials and
    /// the SSH route are resolved under the development gate; the sockets
    /// open after it is released, within the configured deadline. Sentinel
    /// discovery may try multiple endpoints before any user command runs.
    pub async fn open_redis_session(&self, id: String) -> Result<RedisSession, String> {
        let authority = self.development()?;
        let started = tokio::time::Instant::now();
        let (route, connection) = self
            .development_call(move |state| async move {
                Ok(async {
                    let _guard = credentials::mutation_guard(&state.credentials).await;
                    let rows = storage::read_native_connections(&state.pool).await?;
                    if rows
                        .iter()
                        .any(|(connection, valid)| !valid && connection.id() == id)
                    {
                        return Err("Stored connection options are unsupported or unreadable; metadata preserved".into());
                    }
                    let all = rows
                        .into_iter()
                        .map(|(connection, _)| connection)
                        .collect::<Vec<_>>();
                    let mut connection = supported(&all, &id, &authority)?.clone();
                    let StoredConnection::Redis(redis) = &connection else {
                        return Err("Not a Redis connection".into());
                    };
                    let deadline = started + Timeouts::for_connection(redis).open;
                    if !credentials::onboarding_completed(&state.pool).await? {
                        return Err("Configure credential storage before connecting".into());
                    }
                    let mode = crate::app::current_credential_mode(&state).await?;
                    let secrets =
                        crate::credentials::read_all_cached(&state.credentials, mode).await?;
                    connection.set_password(secrets.get(&id).cloned().unwrap_or_default());
                    crate::credentials::hydrate_sentinel(&mut connection, &secrets);
                    crate::backend::bastions::route_probe(&state, connection, deadline)
                        .await
                        .map_err(|reason| match reason {
                            DevelopmentConnectionFailure::SshHostKey => {
                                "The SSH host key changed or is not trusted".to_string()
                            }
                            DevelopmentConnectionFailure::Timeout => {
                                "Timed out opening the SSH route".to_string()
                            }
                            _ => "The SSH route could not be opened".to_string(),
                        })
                }
                .await)
            })
            .await
            .map_err(|_| "Native backend is closing".to_string())??;
        let StoredConnection::Redis(redis) = connection else {
            return Err("Not a Redis connection".into());
        };
        let open = Timeouts::for_connection(&redis).open;
        tokio::time::timeout_at(started + open, RedisSession::connect(redis, Some(route)))
            .await
            .map_err(|_| {
                format!(
                    "Timed out after {} ms connecting to Redis",
                    open.as_millis()
                )
            })?
    }
}

impl RedisSession {
    async fn connect(
        connection: RedisStoredConnection,
        route: Option<crate::backend::bastions::ProbeRoute>,
    ) -> Result<Self, String> {
        let policy = crate::safety::policy::resolve_policy(
            StoredConnection::Redis(connection.clone()).policy(),
        );
        let (routes, sockets, sentinel) = if connection.options.redis_cluster {
            let (routes, sockets) = cluster::open::<2>(&connection).await?;
            (Some(routes), sockets, None)
        } else {
            let (sockets, sentinel) = topology::open_session::<2>(&connection).await?;
            (None, vec![sockets], sentinel)
        };
        let policy = RedisPolicy {
            read_only: policy.read_only,
            confirm_writes: policy.level != crate::safety::policy::SafetyLevel::Disabled,
        };
        let mut active = Connections::new(&connection, policy, routes, sockets);
        active.sentinel = sentinel;
        Ok(Self {
            timeouts: active.timeouts,
            connection_id: connection.id.clone(),
            policy,
            default_db: connection.db_number,
            sentinel: active.sentinel.is_some(),
            cluster_seed: connection.options.redis_cluster.then_some(connection),
            active: tokio::sync::RwLock::new(active),
            _route: route,
        })
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    /// Keep a reviewed inspector edit on the original primary and away
    /// from command-lane state. The write lock also fences new console work.
    async fn edit_guard(
        &self,
        epoch: uuid::Uuid,
        stale: &'static str,
    ) -> Result<tokio::sync::RwLockWriteGuard<'_, Connections>, RedisSessionError> {
        let failed = |reason: &str| RedisSessionError::Failed(reason.into());
        let active = if self.sentinel {
            self.checked_sentinel(true).await?
        } else {
            tokio::time::timeout(self.timeouts.command, self.active.write())
                .await
                .map_err(|_| failed("Redis is busy. No changes were sent"))?
        };
        active.check()?;
        if epoch != active.epoch || active.stale.load(std::sync::atomic::Ordering::Acquire) {
            return Err(failed(stale));
        }
        // Never hide edits in the console's transaction, bypass an AUTH
        // or invalidate the user's WATCH from the inspector.
        if active.console.lock().await.portable_db().is_err() {
            return Err(failed(
                "Finish WATCH or MULTI, or reconnect after a client-specific command",
            ));
        }
        Ok(active)
    }

    pub fn policy(&self) -> RedisPolicy {
        self.policy
    }

    pub fn default_db(&self) -> u8 {
        self.default_db
    }
}

impl Connections {
    fn new(
        connection: &RedisStoredConnection,
        policy: RedisPolicy,
        routes: Option<cluster::Routes>,
        sockets: Vec<[topology::Socket; 2]>,
    ) -> Self {
        let mut console = Vec::with_capacity(sockets.len());
        let mut browse = Vec::with_capacity(sockets.len());
        for [commands, reads] in sockets {
            console.push(Lane::new(commands, connection.db_number));
            browse.push(tokio::sync::Mutex::new(Lane::new(
                reads,
                connection.db_number,
            )));
        }
        Self {
            timeouts: Timeouts::for_connection(connection),
            connection_id: connection.id.clone(),
            policy,
            default_db: connection.db_number,
            epoch: uuid::Uuid::new_v4(),
            stale: std::sync::atomic::AtomicBool::new(false),
            routes,
            sentinel: None,
            console: tokio::sync::Mutex::new(Console::new(console)),
            browse,
            lost: std::sync::Mutex::new(None),
        }
    }

    fn check(&self) -> Result<(), RedisSessionError> {
        match self.lost.lock().unwrap().as_ref() {
            Some(reason) => Err(RedisSessionError::Lost(reason.clone())),
            None => Ok(()),
        }
    }

    fn lose(&self, reason: String) -> RedisSessionError {
        let mut lost = self.lost.lock().unwrap();
        RedisSessionError::Lost(lost.get_or_insert(reason).clone())
    }

    /// One bounded command. Transport failures and timeouts latch the
    /// session; server error replies are returned as `Failed`.
    async fn query<T: redis::FromRedisValue>(
        &self,
        connection: &mut (impl redis::aio::ConnectionLike + Send),
        command: &redis::Cmd,
    ) -> Result<T, RedisSessionError> {
        match tokio::time::timeout(self.timeouts.command, command.query_async(connection)).await {
            Err(_) if self.sentinel.is_some() => Err(self.lose(
                "The Redis primary did not answer. The command outcome is unknown. Reconnect through Sentinel before continuing".into(),
            )),
            Err(_) => Err(self.lose(self.timeouts.message())),
            Ok(Err(error)) if self.topology_changed(&error) => {
                Err(self.lose(cluster::CHANGED.into()))
            }
            Ok(Err(error)) if self.sentinel.is_some() && matches!(
                error.kind(),
                redis::ErrorKind::ReadOnly | redis::ErrorKind::MasterDown
            ) => Err(self.lose(
                "Redis reported a primary change during the command. Check its outcome and reconnect. Nothing was replayed".into(),
            )),
            Ok(Err(error)) if self.sentinel.is_some() && (error.is_io_error() || is_transport(&error)) => Err(self.lose(
                "Lost the Redis primary during the command. Its outcome is unknown. Reconnect through Sentinel before continuing".into(),
            )),
            Ok(Err(error)) if is_transport(&error) => {
                Err(self.lose(redis_connection::redis_err(error)))
            }
            Ok(Err(error)) => Err(RedisSessionError::Failed(redis_connection::redis_err(
                error,
            ))),
            Ok(Ok(value)) => Ok(value),
        }
    }

    /// [`Self::query`] for a pipeline.
    async fn pipeline<T: redis::FromRedisValue>(
        &self,
        connection: &mut MultiplexedConnection,
        pipe: &redis::Pipeline,
    ) -> Result<T, RedisSessionError> {
        match tokio::time::timeout(self.timeouts.command, pipe.query_async(connection)).await {
            Err(_) => Err(self.lose(self.timeouts.message())),
            Ok(Err(error)) if self.topology_changed(&error) => {
                Err(self.lose(cluster::CHANGED.into()))
            }
            Ok(Err(error)) if is_transport(&error) => {
                Err(self.lose(redis_connection::redis_err(error)))
            }
            Ok(Err(error)) => Err(RedisSessionError::Failed(redis_connection::redis_err(
                error,
            ))),
            Ok(Ok(value)) => Ok(value),
        }
    }

    async fn switch_db(&self, lane: &mut Lane, db: u8) -> Result<(), RedisSessionError> {
        if self.routes.is_some() && db != 0 {
            return Err(RedisSessionError::Failed(
                "Redis Cluster only supports database 0".into(),
            ));
        }
        if lane.db != db {
            self.query::<()>(&mut lane.connection, redis::cmd("SELECT").arg(db))
                .await?;
            lane.db = db;
        }
        Ok(())
    }

    /// Measures a whole-value read on the browse lane, in the console's
    /// database, and returns a refusal when it is over its limit. The browse
    /// lane is never inside `MULTI`, so the probe runs now even when the
    /// console command is only queued. Multi-key reads check the aggregate
    /// size, including all duplicate arguments.
    async fn measure(
        &self,
        check: &Preflight,
        db: u8,
        node: usize,
        attempt: &mut Attempt,
    ) -> Result<Option<String>, RedisSessionError> {
        let mut lane = self.browse[node].lock().await;
        if check.head == "MGET" {
            self.switch_db(&mut lane, db).await?;
            let keys = check.keys.iter().map(Vec::as_slice).collect::<Vec<_>>();
            let bytes = self.mget_size(&mut lane.connection, &keys, attempt).await?;
            return Ok(judge(check, bytes));
        }
        let require_size = matches!(
            check.head.as_str(),
            "XREAD" | "GEORADIUS" | "GEORADIUSBYMEMBER"
        );
        let mut pipe = redis::pipe();
        if check.keys.is_empty() {
            pipe.cmd(check.probe);
        } else {
            for key in &check.keys {
                if attempt.asking.is_some() {
                    pipe.cmd("ASKING").ignore();
                }
                pipe.cmd(check.probe).arg(key.as_slice());
            }
        }
        let measured = match self.switch_db(&mut lane, db).await {
            Ok(()) if attempt.slot.is_some() => {
                match tokio::time::timeout(
                    self.timeouts.command,
                    pipe.query_async::<Vec<i64>>(&mut lane.connection),
                )
                .await
                {
                    Err(_) => return Err(self.lose(self.timeouts.message())),
                    Ok(Err(error)) if attempt.capture(&error) => return Err(attempt.interrupted()),
                    Ok(Err(error)) if self.topology_changed(&error) || is_transport(&error) => {
                        return Err(self.lose(redis_connection::redis_err(error)))
                    }
                    Ok(Err(_)) if attempt.asking.is_some() => return Err(attempt.interrupted()),
                    Ok(Err(error)) if require_size => {
                        return Err(RedisSessionError::Failed(redis_connection::redis_err(
                            error,
                        )))
                    }
                    Ok(Err(_)) => return Ok(None),
                    Ok(Ok(sizes)) => Ok(sizes),
                }
            }
            Ok(()) => self.pipeline::<Vec<i64>>(&mut lane.connection, &pipe).await,
            Err(error) => Err(error),
        };
        match measured {
            Ok(sizes) => Ok(judge(
                check,
                sizes
                    .into_iter()
                    .map(|size| size.max(0) as u64)
                    .fold(0, u64::saturating_add),
            )),
            Err(RedisSessionError::Failed(_)) if !require_size => Ok(None),
            Err(lost) => Err(lost),
        }
    }

    /// Database list with exact key totals, and the server version.
    /// `CONFIG GET databases` may be refused on managed servers; the list
    /// then covers every database that holds keys plus the default one.
    pub async fn overview(&self) -> Result<RedisOverview, RedisSessionError> {
        self.check()?;
        if let Some(routes) = &self.routes {
            return self.cluster_overview(routes).await;
        }
        let mut lane = self.browse[0].lock().await;
        let keyspace: String = self
            .query(&mut lane.connection, redis::cmd("INFO").arg("keyspace"))
            .await?;
        let server: String = self
            .query(&mut lane.connection, redis::cmd("INFO").arg("server"))
            .await?;
        let cluster_node = match info_field(&server, "redis_mode").as_deref() {
            Some("cluster") => true,
            Some("standalone") => false,
            _ => {
                let cluster: String = self
                    .query(&mut lane.connection, redis::cmd("INFO").arg("cluster"))
                    .await?;
                info_field(&cluster, "cluster_enabled").as_deref() == Some("1")
            }
        };
        // Cluster nodes accept only database zero, even if CONFIG lists more.
        let configured = if cluster_node {
            Some(1)
        } else {
            match self
                .query::<redis::Value>(
                    &mut lane.connection,
                    redis::cmd("CONFIG").arg("GET").arg("databases"),
                )
                .await
            {
                Ok(reply) => crate::redis::capabilities::parse_config_get_value(reply)
                    .and_then(|count| count.parse::<u32>().ok()),
                Err(RedisSessionError::Failed(_)) => None,
                Err(lost) => return Err(lost),
            }
        };
        Ok(RedisOverview {
            cluster_node,
            cluster_primaries: None,
            databases: databases(configured, &parse_keyspace(&keyspace), self.default_db),
            default_db: self.default_db,
            version: info_field(&server, "redis_version")
                .or_else(|| info_field(&server, "valkey_version")),
        })
    }

    /// One bounded keyspace page: up to [`REDIS_SCAN_CALLS`] SCAN calls until
    /// [`REDIS_SCAN_COUNT`] names arrive, then one pipelined `TYPE` per name.
    pub async fn scan(
        &self,
        db: u8,
        cursor: Option<String>,
        pattern: &str,
    ) -> Result<RedisScanPage, RedisSessionError> {
        self.check()?;
        if pattern.is_empty() || pattern.len() > PATTERN_BYTES {
            return Err(RedisSessionError::Failed(format!(
                "Key pattern must be 1–{PATTERN_BYTES} bytes"
            )));
        }
        let (node, mut cursor) = self.parse_cursor(cursor.as_deref().unwrap_or("0"))?;
        let mut lane = self.browse[node].lock().await;
        self.switch_db(&mut lane, db).await?;
        let mut names: Vec<Vec<u8>> = Vec::new();
        for _ in 0..REDIS_SCAN_CALLS {
            let (next, batch): (String, Vec<Vec<u8>>) = self
                .query(
                    &mut lane.connection,
                    redis::cmd("SCAN")
                        .arg(&cursor)
                        .arg("MATCH")
                        .arg(pattern)
                        .arg("COUNT")
                        .arg(REDIS_SCAN_COUNT),
                )
                .await?;
            // COUNT is only a hint. Advancing the cursor after truncating
            // a batch would hide keys and could report a false completion.
            if batch.len() > REDIS_PAGE_KEYS - names.len() {
                return Err(RedisSessionError::Failed(format!(
                    "Scan incomplete. The server returned more than {REDIS_PAGE_KEYS} keys in one page. Narrow the pattern."
                )));
            }
            names.extend(batch);
            cursor = next;
            if cursor == "0" || names.len() >= REDIS_SCAN_COUNT as usize {
                break;
            }
        }
        if let Some(routes) = &self.routes {
            if names
                .iter()
                .any(|key| routes.owner(routing::slot(key)) != node)
            {
                return Err(self.invalidate_scan());
            }
        }
        let kinds: Vec<String> = if names.is_empty() {
            Vec::new()
        } else {
            let mut pipe = redis::pipe();
            for name in &names {
                pipe.cmd("TYPE").arg(name);
            }
            match tokio::time::timeout(
                self.timeouts.command,
                pipe.query_async(&mut lane.connection),
            )
            .await
            {
                Err(_) => return Err(self.lose(self.timeouts.message())),
                Ok(Err(error)) if self.topology_changed(&error) => {
                    return Err(self.invalidate_scan())
                }
                Ok(Err(error)) if is_transport(&error) => {
                    return Err(self.lose(redis_connection::redis_err(error)))
                }
                Ok(Err(error)) => {
                    return Err(RedisSessionError::Failed(redis_connection::redis_err(
                        error,
                    )))
                }
                Ok(Ok(kinds)) => kinds,
            }
        };
        if kinds.len() != names.len() {
            return Err(RedisSessionError::Failed(
                "Scan incomplete. Redis omitted key types".into(),
            ));
        }
        drop(lane);
        let next_cursor = self.next_cursor(node, &cursor).await?;
        Ok(RedisScanPage {
            keys: names
                .into_iter()
                .zip(kinds)
                .map(|(name, kind)| RedisKey { name, kind })
                .collect(),
            next_cursor,
        })
    }

    /// Runs one console command on the console lane after the CLI guard, the
    /// console policy, the connection's read-only/confirmation policy and,
    /// for whole-value reads, a size check. Arguments are raw bytes, so keys
    /// that are not UTF-8 can be named. Refusals come before confirmations.
    pub async fn run(
        &self,
        tokens: &[Vec<u8>],
        confirmed: bool,
        attempt: &mut Attempt,
    ) -> Result<RedisConsoleOutcome, RedisSessionError> {
        self.check()?;
        let mut console = self.console.lock().await;
        self.check()?;
        console.run(self, tokens, confirmed, attempt).await
    }

    /// Metadata and one page of a key on the browse lane.
    pub async fn inspect(
        &self,
        db: u8,
        key: &[u8],
        page: Option<&RedisKeyPage>,
        attempt: &mut Attempt,
    ) -> Result<RedisKeyInspection, RedisSessionError> {
        self.check()?;
        if page.is_some_and(|p| p.epoch != self.epoch) {
            return Err(RedisSessionError::Failed(
                "The Redis session changed. Refresh the key".into(),
            ));
        }
        let node = self.routes.as_ref().map_or(0, |routes| {
            let slot = routing::slot(key);
            attempt.slot = Some(slot);
            attempt.asking.unwrap_or_else(|| routes.owner(slot))
        });
        let mut lane = self.browse[node].lock().await;
        self.switch_db(&mut lane, db).await?;
        let result = tokio::time::timeout(
            self.timeouts.command,
            inspect_on(
                &mut attempt.wire(&mut lane.connection),
                &self.connection_id,
                self.epoch,
                db,
                key,
                page,
            ),
        )
        .await;
        if attempt.redirect.is_some() {
            return Err(attempt.interrupted());
        }
        match result {
            Err(_) => Err(self.lose(self.timeouts.message())),
            Ok(Ok(inspection)) => Ok(inspection),
            Ok(Err(message)) => {
                // The inspector reports text only; a PING tells a server
                // error apart from a dead connection.
                self.query::<String>(&mut lane.connection, &redis::cmd("PING"))
                    .await?;
                Err(RedisSessionError::Failed(message))
            }
        }
    }
}

fn is_transport(error: &redis::RedisError) -> bool {
    error.is_unrecoverable_error() || error.is_timeout() || error.is_connection_dropped()
}

/// The policy decision for one console command; `None` runs it. Every
/// refusal is decided before any confirmation, so a command that can never
/// run is not first offered for confirmation.
pub(crate) fn admit(
    tokens: &[Vec<u8>],
    confirmed: bool,
    policy: RedisPolicy,
    in_multi: bool,
) -> Option<RedisConsoleOutcome> {
    let refused = |reason: String| Some(RedisConsoleOutcome::Refused { reason });
    if tokens.len() > REDIS_COMMAND_TOKENS
        || tokens.iter().map(Vec::len).sum::<usize>() > REDIS_COMMAND_BYTES
    {
        return refused(format!(
            "Commands are limited to {REDIS_COMMAND_TOKENS} arguments and {} KiB",
            REDIS_COMMAND_BYTES / 1024
        ));
    }
    // Command names and keywords are ASCII; a lossy view classifies them
    // while the command itself is sent with the raw bytes.
    let words: Vec<String> = tokens
        .iter()
        .map(|token| String::from_utf8_lossy(token).into_owned())
        .collect();
    let guarded = cli::guard(&words, confirmed);
    if let Some(cli::RunCommandResult::Rejected { reason }) = &guarded {
        return refused(reason.replace("Pub/Sub tab", "a Pub/Sub tool"));
    }
    let class = match search::parse(tokens) {
        Err(reason) => return refused(reason.into()),
        Ok(Some(_)) if in_multi => return refused("Run Redis Search outside MULTI".into()),
        Ok(Some(_)) => console_policy::ConsoleCommand::Read,
        Ok(None) => console_policy::classify(&words),
    };
    match &class {
        console_policy::ConsoleCommand::Refused(reason) => return refused(reason.clone()),
        console_policy::ConsoleCommand::Write if policy.read_only => {
            return refused("This connection is read-only".into());
        }
        console_policy::ConsoleCommand::ReadScript if policy.read_only => {
            return refused(
                "Scripts can run unbounded on the server and are not available on read-only connections"
                    .into(),
            );
        }
        _ => {}
    }
    let head = words
        .first()
        .map(|word| word.to_uppercase())
        .unwrap_or_default();
    if head == "SELECT" {
        if in_multi {
            return refused(
                "SELECT inside MULTI would only run at EXEC and leave the prompt's database unknown; run it before MULTI or after EXEC"
                    .into(),
            );
        }
        if tokens.len() == 2 && database_index(&tokens[1]).is_none() {
            return refused("The console can switch to databases 0–255".into());
        }
    }
    if let Some(cli::RunCommandResult::NeedsConfirmation { command, severity }) = guarded {
        return Some(RedisConsoleOutcome::NeedsConfirmation {
            reason: if severity == "soft" {
                format!(
                    "{command} walks the whole keyspace and can block the server; SCAN 0 MATCH <pattern> COUNT 100 pages through it instead"
                )
            } else {
                format!("{command} is destructive")
            },
            command,
        });
    }
    if class == console_policy::ConsoleCommand::Write && policy.confirm_writes && !confirmed {
        return Some(RedisConsoleOutcome::NeedsConfirmation {
            command: head,
            reason: "Writes on this connection need confirmation".into(),
        });
    }
    None
}

/// A console argument as an upper-case word (lossy for non-UTF-8 bytes).
fn word(token: &[u8]) -> String {
    String::from_utf8_lossy(token).to_uppercase()
}

fn integer(token: Option<&Vec<u8>>) -> Option<i64> {
    std::str::from_utf8(token?).ok()?.parse().ok()
}

/// A `SELECT` argument the console can track.
fn database_index(token: &[u8]) -> Option<u8> {
    std::str::from_utf8(token).ok()?.parse().ok()
}

/// How a probe's total maps to the size of the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Window {
    /// The whole value: the probe total is the reply size.
    All,
    /// A rank range over a collection the probe measured.
    Rank { start: i64, stop: i64 },
}

/// A size check to run before a whole-value console read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preflight {
    head: String,
    /// Integer-reply probe, run once per key (once when there are none).
    probe: &'static str,
    keys: Vec<Vec<u8>>,
    window: Window,
    limit: u64,
    unit: &'static str,
    /// The bounded form to suggest instead.
    hint: String,
}

/// The size check for a console command whose reply can be a whole value
/// of unbounded size, or `None` when the command is bounded by its own
/// arguments (a small range, `LIMIT`, `COUNT`) or is not a whole-value read.
pub(crate) fn preflight(tokens: &[Vec<u8>]) -> Option<Preflight> {
    let head = word(tokens.first()?);
    let key = tokens.get(1);
    // Index of an option keyword after the key.
    let option = |keyword: &[u8]| {
        tokens
            .iter()
            .skip(2)
            .position(|token| token.eq_ignore_ascii_case(keyword))
            .map(|at| at + 2)
    };
    let within = |count: Option<i64>| {
        count.is_some_and(|count| count >= 0 && count as u64 <= REDIS_CONSOLE_ELEMENTS)
    };
    // `LIMIT offset count` with a count within the limit.
    let limited = || within(option("LIMIT".as_bytes()).and_then(|at| integer(tokens.get(at + 2))));
    let elements = |probe: &'static str, key: &Vec<u8>, window: Window, hint: String| Preflight {
        head: head.clone(),
        probe,
        keys: vec![key.clone()],
        window,
        limit: REDIS_CONSOLE_ELEMENTS,
        unit: "elements",
        hint,
    };
    let scan = |command: &str, key: &Vec<u8>| {
        format!(
            "Page through it with {command} {} 0 COUNT 100",
            quote_arg(key)
        )
    };
    let check = match head.as_str() {
        "GET" | "GETDEL" | "GETEX" | "GETSET" => {
            let key = key?;
            Preflight {
                head: head.clone(),
                probe: "STRLEN",
                keys: vec![key.clone()],
                window: Window::All,
                limit: REDIS_CONSOLE_STRING_BYTES,
                unit: "bytes",
                hint: format!(
                    "Read a slice with GETRANGE {} 0 {}",
                    quote_arg(key),
                    REDIS_CONSOLE_STRING_BYTES - 1
                ),
            }
        }
        "MGET" if tokens.len() > 1 => Preflight {
            head: head.clone(),
            probe: "STRLEN",
            keys: tokens[1..].to_vec(),
            window: Window::All,
            limit: REDIS_CONSOLE_STRING_BYTES,
            unit: "bytes",
            hint: "Read fewer keys at a time, or slices with GETRANGE".into(),
        },
        "LRANGE" | "ZRANGE" | "ZREVRANGE" => {
            let key = key?;
            let probe = if head == "LRANGE" { "LLEN" } else { "ZCARD" };
            if head == "ZRANGE"
                && (option("BYSCORE".as_bytes()).is_some() || option("BYLEX".as_bytes()).is_some())
            {
                if limited() {
                    return None;
                }
                elements(
                    probe,
                    key,
                    Window::All,
                    format!("Add LIMIT 0 100, or {}", scan("ZSCAN", key)),
                )
            } else {
                let (start, stop) = (integer(tokens.get(2))?, integer(tokens.get(3))?);
                if small_range(start, stop) {
                    return None;
                }
                elements(
                    probe,
                    key,
                    Window::Rank { start, stop },
                    format!("Read a window, e.g. {head} {} 0 99", quote_arg(key)),
                )
            }
        }
        "ZRANGEBYSCORE" | "ZREVRANGEBYSCORE" | "ZRANGEBYLEX" | "ZREVRANGEBYLEX" => {
            let key = key?;
            if limited() {
                return None;
            }
            elements(
                "ZCARD",
                key,
                Window::All,
                format!("Add LIMIT 0 100, or {}", scan("ZSCAN", key)),
            )
        }
        "HGETALL" | "HKEYS" | "HVALS" => {
            let key = key?;
            elements("HLEN", key, Window::All, scan("HSCAN", key))
        }
        "SMEMBERS" => {
            let key = key?;
            elements("SCARD", key, Window::All, scan("SSCAN", key))
        }
        "XRANGE" | "XREVRANGE" => {
            let key = key?;
            if within(option("COUNT".as_bytes()).and_then(|at| integer(tokens.get(at + 1)))) {
                return None;
            }
            elements("XLEN", key, Window::All, "Add COUNT 100".into())
        }
        "XREAD" => {
            let at = tokens
                .iter()
                .position(|v| v.eq_ignore_ascii_case(b"STREAMS"))?;
            let rest = &tokens[at + 1..];
            let n = rest.len() / 2;
            if n == 0 || n * 2 != rest.len() {
                return None;
            }
            if tokens[..at].windows(2).any(|pair| {
                pair[0].eq_ignore_ascii_case(b"COUNT")
                    && integer(Some(&pair[1])).is_some_and(|count| {
                        count > 0 && count as u64 <= REDIS_CONSOLE_ELEMENTS / n as u64
                    })
            }) {
                return None;
            }
            Preflight {
                head: head.clone(),
                probe: "XLEN",
                keys: rest[..n].to_vec(),
                window: Window::All,
                limit: REDIS_CONSOLE_ELEMENTS,
                unit: "stream entries",
                hint: "Add COUNT before STREAMS to limit each stream".into(),
            }
        }
        "GEORADIUS" | "GEORADIUSBYMEMBER" => {
            let start = if head == "GEORADIUS" { 6 } else { 5 };
            if tokens.get(start..)?.windows(2).any(|pair| {
                pair[0].eq_ignore_ascii_case(b"STORE")
                    || pair[0].eq_ignore_ascii_case(b"STOREDIST")
                    || (pair[0].eq_ignore_ascii_case(b"COUNT")
                        && integer(Some(&pair[1]))
                            .is_some_and(|n| n > 0 && n as u64 <= REDIS_CONSOLE_ELEMENTS))
            }) {
                return None;
            }
            elements("ZCARD", key?, Window::All, "Add COUNT 100".into())
        }
        "KEYS" => Preflight {
            head: head.clone(),
            probe: "DBSIZE",
            keys: Vec::new(),
            window: Window::All,
            limit: REDIS_CONSOLE_KEYS,
            unit: "keys",
            hint: format!(
                "Page through them with SCAN 0 MATCH {} COUNT 100",
                key.map_or_else(|| "*".to_owned(), |pattern| quote_arg(pattern))
            ),
        },
        _ => return None,
    };
    Some(check)
}

/// A non-negative range no wider than the element limit needs no probe.
fn small_range(start: i64, stop: i64) -> bool {
    start >= 0 && stop >= 0 && (stop < start || ((stop - start) as u64) < REDIS_CONSOLE_ELEMENTS)
}

/// Elements a rank range covers in a collection of `len` elements
/// (`LRANGE`/`ZRANGE` semantics: negative indexes count from the end).
pub(crate) fn range_len(len: u64, start: i64, stop: i64) -> u64 {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    let start = if start < 0 {
        start.saturating_add(len).max(0)
    } else {
        start
    };
    let stop = if stop < 0 {
        stop.saturating_add(len)
    } else {
        stop
    }
    .min(len - 1);
    if start > stop || start >= len {
        0
    } else {
        (stop - start) as u64 + 1
    }
}

/// The refusal for a measured whole-value read, if it is over its limit.
pub(crate) fn judge(check: &Preflight, total: u64) -> Option<String> {
    let size = match check.window {
        Window::All => total,
        Window::Rank { start, stop } => range_len(total, start, stop),
    };
    (size > check.limit).then(|| {
        format!(
            "{} covers {size} {}, over the console's limit of {}. {}.",
            check.head, check.unit, check.limit, check.hint
        )
    })
}

/// One argument as it would be typed in the console: bare when it is plain
/// printable ASCII, otherwise double-quoted with `redis-cli` escapes
/// (`\xHH` for any other byte), so it round-trips through the tokenizer.
pub(crate) fn quote_arg(bytes: &[u8]) -> String {
    let bare = |byte: &u8| byte.is_ascii_graphic() && !matches!(*byte, b'"' | b'\'' | b'\\');
    if !bytes.is_empty() && bytes.iter().all(bare) {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    for &byte in bytes {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b' ' => out.push(' '),
            byte if byte.is_ascii_graphic() => out.push(char::from(byte)),
            byte => out.push_str(&format!("\\x{byte:02x}")),
        }
    }
    out.push('"');
    out
}

async fn inspect_on(
    connection: &mut (impl redis::aio::ConnectionLike + Send),
    connection_id: &str,
    epoch: uuid::Uuid,
    db: u8,
    key: &[u8],
    page: Option<&RedisKeyPage>,
) -> Result<RedisKeyInspection, String> {
    let id = || connection_id.to_owned();
    let metadata = key_inspector::fetch_key_metadata_on(
        connection,
        &KeyPayload {
            connection_id: id(),
            key,
        },
    )
    .await?;
    if page.is_some_and(|p| p.kind != metadata.r#type) {
        return Err("The Redis key type changed. Refresh the key".into());
    }
    let first = page::Position::default();
    let position = page.map_or(&first, |p| &p.position);
    let start = position.rank()?;
    let mut next = None;
    let mut budget = Budget::default();
    let mut series = None;
    let mut module = None;
    let mut longer = false;
    let value = match metadata.r#type.as_str() {
        "none" => RedisKeyValue::Missing,
        "string" => {
            // A one-byte lookahead distinguishes a full last page from a
            // prefix without relying on a separate STRLEN observation.
            let end = start
                .checked_add(i64::from(REDIS_INSPECT_STRING_BYTES))
                .ok_or("Invalid byte offset")?;
            let mut bytes: Vec<u8> = redis::cmd("GETRANGE")
                .arg(key)
                .arg(start)
                .arg(end)
                .query_async(connection)
                .await
                .map_err(redis_connection::redis_err)?;
            if start > 0 && bytes.is_empty() {
                return Err("The string changed. Refresh the key".into());
            }
            let extent = start as u64 + bytes.len() as u64;
            next = position.string(&mut bytes);
            let total_bytes = if next.is_some() {
                metadata.element_count.unwrap_or_default().max(extent)
            } else {
                extent
            };
            RedisKeyValue::String {
                value: bound_bytes(bytes, &mut budget),
                total_bytes,
            }
        }
        "hash" => {
            let reply = key_inspector::fetch_hash_on(
                connection,
                &FetchHashPayload {
                    connection_id: id(),
                    key,
                    mode: HashMode::Scan,
                    count: REDIS_INSPECT_ITEMS,
                    cursor: position.cursor.clone(),
                    pattern: None,
                },
            )
            .await?;
            let (rows, more) = position.scan(
                reply.entries,
                reply.next_cursor,
                &mut budget,
                |(k, v), b| (bound(k, b), bound(v, b)),
            )?;
            next = more;
            RedisKeyValue::Hash(rows)
        }
        "list" => {
            let reply = key_inspector::fetch_list_on(
                connection,
                &FetchListPayload {
                    connection_id: id(),
                    key,
                    start,
                    stop: start + i64::from(REDIS_INSPECT_ITEMS),
                    reverse: false,
                },
            )
            .await?;
            let (rows, more) = position.range(reply.items, &mut budget, bound);
            next = more;
            RedisKeyValue::List(rows)
        }
        "set" => {
            let reply = key_inspector::fetch_set_on(
                connection,
                &FetchSetPayload {
                    connection_id: id(),
                    key,
                    mode: SetMode::Scan,
                    count: REDIS_INSPECT_ITEMS,
                    cursor: position.cursor.clone(),
                    pattern: None,
                },
            )
            .await?;
            let (rows, more) =
                position.scan(reply.members, reply.next_cursor, &mut budget, bound)?;
            next = more;
            RedisKeyValue::Set(rows)
        }
        "zset" => {
            let reply = key_inspector::fetch_sorted_set_on(
                connection,
                &FetchSortedSetPayload {
                    connection_id: id(),
                    key,
                    mode: ZsetMode::Rank,
                    start,
                    stop: start + i64::from(REDIS_INSPECT_ITEMS),
                    reverse: false,
                    score_min: None,
                    score_max: None,
                },
            )
            .await?;
            let (rows, more) = position.range(reply.entries, &mut budget, |(member, score), b| {
                (bound(member, b), score)
            });
            next = more;
            RedisKeyValue::SortedSet(rows)
        }
        "stream" => {
            let reply = key_inspector::fetch_stream_on(
                connection,
                &FetchStreamPayload {
                    connection_id: id(),
                    key,
                    start: position.cursor.clone().unwrap_or_else(|| "-".into()),
                    end: "+".into(),
                    count: REDIS_INSPECT_ITEMS + 1,
                    reverse: false,
                },
            )
            .await?;
            if page.is_none() {
                let prefix =
                    &reply.entries[..reply.entries.len().min(REDIS_INSPECT_ITEMS as usize)];
                module =
                    module_edit::Snapshot::stream(epoch, db, key, metadata.element_count, prefix)
                        .map(std::sync::Arc::new);
            }
            let (rows, more) = position.range(reply.entries, &mut budget, |entry, b| {
                (entry.id, bound_pairs(entry.fields, b))
            });
            next = more;
            if let (Some(pos), Some((id, _))) = (&mut next, rows.last()) {
                let (ms, sequence) = id.split_once('-').ok_or("Invalid stream ID")?;
                let ms = ms.parse::<u64>().map_err(|_| "Invalid stream ID")?;
                let sequence = sequence.parse::<u64>().map_err(|_| "Invalid stream ID")?;
                // An inclusive lower bound also works before Redis 6.2.
                pos.cursor = Some(match sequence.checked_add(1) {
                    Some(n) => format!("{ms}-{n}"),
                    None => format!("{}-0", ms.checked_add(1).ok_or("Invalid stream ID")?),
                });
            }
            RedisKeyValue::Stream(rows)
        }
        other if json::is_json(other) => json::read(connection, epoch, db, key.to_vec()).await?,
        other => {
            use key_inspector::modules::{inspect, Preview};
            match inspect(connection, other, key, REDIS_INSPECT_ITEMS).await? {
                Preview::Rows { rows, truncated } => {
                    longer = truncated;
                    let fields = bound_pairs(rows, &mut budget);
                    module = module_edit::Snapshot::capture(epoch, db, key, other, &fields)
                        .map(std::sync::Arc::new);
                    if other == "TSDB-TYPE" {
                        series = sample::Snapshot::capture(epoch, db, key.to_vec(), &fields)
                            .map(std::sync::Arc::new);
                    }
                    RedisKeyValue::Module(fields)
                }
                Preview::Unavailable(command) => RedisKeyValue::Unsupported(format!(
                    "Could not read {command}. Check module availability, key type and access"
                )),
                Preview::Unknown => RedisKeyValue::Unsupported(format!(
                    "The {other} type has no viewer yet; use the console"
                )),
            }
        }
    };
    // A collection can have more pages while the displayed elements are
    // complete. A cut byte sequence, by contrast, must never reach a review.
    let entries = if budget.truncated
        || (metadata.r#type == "string" && (page.is_some() || next.is_some()))
    {
        None
    } else {
        entry::Snapshot::capture(
            epoch,
            db,
            key,
            &value,
            metadata.element_count,
            position.offset,
        )
    };
    longer |= next.is_some();
    Ok(RedisKeyInspection {
        offset: position.offset,
        page_cut: budget.truncated,
        next_page: next.map(|position| RedisKeyPage {
            epoch,
            db,
            position,
            kind: metadata.r#type.clone(),
            key: page.map_or_else(|| key.into(), |page| page.key.clone()),
        }),
        entries,
        series,
        module,
        kind: metadata.r#type,
        ttl_seconds: metadata.ttl_seconds,
        encoding: metadata.encoding,
        length: metadata.element_count,
        value,
        truncated: longer || budget.truncated,
    })
}

struct Budget {
    nodes: usize,
    bytes: usize,
    truncated: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            nodes: REDIS_REPLY_NODES,
            bytes: REDIS_REPLY_BYTES,
            truncated: false,
        }
    }
}

fn bound_pairs(
    pairs: Vec<(SerializedValue, SerializedValue)>,
    budget: &mut Budget,
) -> Vec<(RedisValue, RedisValue)> {
    let mut out = Vec::new();
    for (index, (field, value)) in pairs.into_iter().enumerate() {
        if budget.nodes < 2 || index >= REDIS_INSPECT_ITEMS as usize {
            budget.truncated = true;
            break;
        }
        out.push((bound(field, budget), bound(value, budget)));
    }
    out
}

/// Text within the byte budget, cut on a character boundary with an
/// ellipsis.
fn cut_text(value: String, budget: &mut Budget) -> String {
    if value.len() <= budget.bytes {
        budget.bytes -= value.len();
        return value;
    }
    let mut end = budget.bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    budget.bytes = 0;
    budget.truncated = true;
    format!("{}…", &value[..end])
}

/// Converts a raw console reply within the node and byte budget by walking
/// the `redis::Value` itself: the reply is never serialized whole first, and
/// nothing past the budget is copied, decoded or hex-expanded. Strings
/// follow [`crate::redis::value::encode_string`]: printable UTF-8 as text,
/// anything else as `0x` hex.
fn bound_reply(value: redis::Value, budget: &mut Budget) -> RedisValue {
    budget.nodes = budget.nodes.saturating_sub(1);
    match value {
        redis::Value::Nil => RedisValue::Nil,
        redis::Value::Int(value) => RedisValue::Int(value),
        redis::Value::Okay => RedisValue::Status(cut_text("OK".into(), budget)),
        redis::Value::SimpleString(value) | redis::Value::VerbatimString { text: value, .. } => {
            RedisValue::Status(cut_text(value, budget))
        }
        redis::Value::BulkString(bytes) => bound_bytes(bytes, budget),
        redis::Value::Double(value) => RedisValue::Text(cut_text(value.to_string(), budget)),
        redis::Value::Boolean(value) => RedisValue::Text(cut_text(value.to_string(), budget)),
        redis::Value::BigNumber(value) => RedisValue::Text(cut_text(value.to_string(), budget)),
        redis::Value::ServerError(error) => RedisValue::Error(cut_text(
            error.details().unwrap_or("server error").to_owned(),
            budget,
        )),
        redis::Value::Attribute { data, .. } => bound_reply(*data, budget),
        redis::Value::Array(values)
        | redis::Value::Set(values)
        | redis::Value::Push { data: values, .. } => {
            let total = values.len();
            bound_sequence(values.into_iter(), total, budget)
        }
        redis::Value::Map(entries) => {
            let total = entries.len().saturating_mul(2);
            bound_sequence(
                entries.into_iter().flat_map(|(key, value)| [key, value]),
                total,
                budget,
            )
        }
    }
}

fn bound_sequence(
    values: impl Iterator<Item = redis::Value>,
    total: usize,
    budget: &mut Budget,
) -> RedisValue {
    let mut out = Vec::new();
    for value in values {
        if budget.nodes == 0 || budget.bytes == 0 {
            break;
        }
        out.push(bound_reply(value, budget));
    }
    if out.len() < total {
        budget.truncated = true;
        out.push(RedisValue::Omitted(total - out.len()));
    }
    RedisValue::Array(out)
}

/// One bulk string within the budget. The text-or-hex decision reads the
/// whole value without allocating; only the kept prefix is converted.
fn bound_bytes(mut bytes: Vec<u8>, budget: &mut Budget) -> RedisValue {
    let printable = std::str::from_utf8(&bytes).is_ok_and(|text| {
        !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    });
    if printable {
        let cut = bytes.len() > budget.bytes;
        if cut {
            let mut end = budget.bytes;
            // Back up to a character boundary: never split a UTF-8 sequence.
            while end > 0 && bytes[end] & 0xC0 == 0x80 {
                end -= 1;
            }
            bytes.truncate(end);
            budget.bytes = 0;
            budget.truncated = true;
        } else {
            budget.bytes -= bytes.len();
        }
        let mut text = String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        if cut {
            text.push('…');
        }
        return RedisValue::Text(text);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let whole = bytes.len().saturating_mul(2).saturating_add(2);
    let keep = if whole <= budget.bytes {
        bytes.len()
    } else {
        budget.truncated = true;
        budget.bytes.saturating_sub(2) / 2
    };
    let mut hex = String::with_capacity(keep * 2 + 2 + '…'.len_utf8());
    hex.push_str("0x");
    for byte in &bytes[..keep] {
        hex.push(char::from(HEX[usize::from(byte >> 4)]));
        hex.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    budget.bytes = budget.bytes.saturating_sub(hex.len());
    if keep < bytes.len() {
        hex.push('…');
    }
    RedisValue::Bytes(hex)
}

/// Converts an inspector reply within the node and byte budget. Text is cut
/// on a character boundary with an ellipsis; arrays end with `Omitted(n)`.
fn bound(value: SerializedValue, budget: &mut Budget) -> RedisValue {
    budget.nodes = budget.nodes.saturating_sub(1);
    let mut text = |value: String| cut_text(value, budget);
    match value {
        SerializedValue::Nil => RedisValue::Nil,
        SerializedValue::Int { value } => RedisValue::Int(value),
        SerializedValue::Status { value } => RedisValue::Status(text(value)),
        SerializedValue::Error { value } => RedisValue::Error(text(value)),
        SerializedValue::String { value, encoding } if encoding == "hex" => {
            RedisValue::Bytes(text(value))
        }
        SerializedValue::String { value, .. } => RedisValue::Text(text(value)),
        SerializedValue::Array { value } => {
            let total = value.len();
            let mut out = Vec::new();
            for element in value {
                if budget.nodes == 0 || budget.bytes == 0 {
                    break;
                }
                out.push(bound(element, budget));
            }
            if out.len() < total {
                budget.truncated = true;
                out.push(RedisValue::Omitted(total - out.len()));
            }
            RedisValue::Array(out)
        }
    }
}

/// `dbN` → key total from `INFO keyspace` lines like `db0:keys=3,expires=0`.
pub(crate) fn parse_keyspace(info: &str) -> Vec<(u8, u64)> {
    info.lines()
        .filter_map(|line| {
            let (name, fields) = line.trim().split_once(':')?;
            let index = name.strip_prefix("db")?.parse::<u8>().ok()?;
            let keys = fields
                .split(',')
                .find_map(|field| field.strip_prefix("keys="))?
                .parse()
                .ok()?;
            Some((index, keys))
        })
        .collect()
}

fn info_field(info: &str, name: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (field, value) = line.trim().split_once(':')?;
        (field == name).then(|| value.to_owned())
    })
}

/// Every configured database up to [`REDIS_MAX_DATABASES`]; without a
/// configured count, the default database and every one holding keys.
pub(crate) fn databases(
    configured: Option<u32>,
    keyspace: &[(u8, u64)],
    default_db: u8,
) -> Vec<RedisDatabase> {
    let keys = |index: u8| {
        keyspace
            .iter()
            .find(|(db, _)| *db == index)
            .map_or(0, |(_, keys)| *keys)
    };
    let indexes: Vec<u8> = match configured {
        Some(count) => (0..count.min(u32::from(REDIS_MAX_DATABASES)))
            .map(|db| db as u8)
            .collect(),
        None => {
            let mut indexes: Vec<u8> = keyspace
                .iter()
                .map(|(db, _)| *db)
                .chain([default_db])
                .collect();
            indexes.sort_unstable();
            indexes.dedup();
            indexes
        }
    };
    indexes
        .into_iter()
        .map(|index| RedisDatabase {
            index,
            keys: keys(index),
        })
        .collect()
}

#[cfg(test)]
#[path = "redis_session_tests.rs"]
mod tests;
