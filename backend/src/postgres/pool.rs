//! Connection pool cache for PostgreSQL.
mod routed;

use std::collections::HashMap;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use sqlx::{
    pool::PoolConnection,
    postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions},
    Postgres,
};

use crate::postgres::connect_spec::ResolvedPostgresConnectSpec;
use crate::StoredConnection;

/// Per-connection pool cache. Keyed by `connection_id`. Each pool allows
/// up to 5 concurrent connections (enough for health checks, schema loads,
/// and queries without exhausting PG's connection slots). Idle connections
/// are reaped after 5 minutes.
static POOL_CACHE: Lazy<Mutex<HashMap<String, PgPool>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Maximum connections per pool. Desktop app typically only needs a few
/// concurrent operations against the same database.
const MAX_POOL_SIZE: u32 = 5;

/// Idle timeout before a pooled connection is closed.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Build `PgConnectOptions` from the shared connect spec (ADR-0006).
///
/// Two knobs the dedicated driver honours are *not* applied here because
/// SQLx 0.8 has no setter for them: TCP keepalive (`keepalive_seconds`)
/// and a distinct TLS name. Unsupported identity settings are refused
/// before consulting the pool cache.
fn build_connect_options(spec: &ResolvedPostgresConnectSpec) -> PgConnectOptions {
    let mut options = PgConnectOptions::new_without_pgpass()
        .host(&spec.host)
        .username(&spec.user)
        .database(&spec.database)
        .port(spec.port)
        // `Some("")` is intentional: it makes the stored value authoritative
        // and prevents SQLx from consulting `.pgpass` for passwordless records.
        .password(&spec.password);
    if spec.host.starts_with('/') {
        options = options.socket(&spec.host);
    }
    if let Some(name) = &spec.driver_options.application_name {
        options = options.application_name(name);
    }
    options = super::tls::apply_to_pg_options(&spec.tls, options);
    options
}

/// Get or create a `PgPool` for the given connection. Pools are cached
/// per `connection_id` so repeated operations reuse TCP connections.
async fn pool_for(connection: &StoredConnection) -> Result<PgPool, String> {
    let StoredConnection::PostgreSQL(pg) = connection else {
        return Err(
            "postgres::pool_for reached with a non-PostgreSQL connection — dispatch bug"
                .to_string(),
        );
    };

    let spec = super::connect_spec::pool_spec(pg).await?;
    let reusable = spec.driver_options.passfile.is_none();
    let id = pg.id.clone();

    // Fast path: pool already exists. Connection saves run through the socket
    // lifecycle fence and evict this entry before the next operation.
    if reusable {
        let cache = POOL_CACHE.lock().expect("pg pool cache poisoned");
        if let Some(pool) = cache.get(&id) {
            return Ok(pool.clone());
        }
    }

    // Slow path: build a new pool.
    let mut options = build_connect_options(&spec);
    let mut driver_options = spec.driver_options.clone();
    let mut read_only = spec.safety_policy.read_only;
    // SQLx cannot observe the protocol, so only an address-known or already
    // observed transaction pooler is recognised here. Through one, session
    // SETs would stay on shared server processes and a cached named statement
    // would be missing on the next transaction's server.
    if super::dedicated::known_pooling(&spec)
        .is_some_and(crate::ConnectionPooling::pools_transactions)
    {
        driver_options = Default::default();
        read_only = false;
        options = options.statement_cache_capacity(0);
    }

    let build = PgPoolOptions::new()
        .max_connections(if reusable { MAX_POOL_SIZE } else { 1 })
        .idle_timeout(IDLE_TIMEOUT)
        .after_connect(move |conn, _meta| {
            let driver_options = driver_options.clone();
            Box::pin(async move {
                // A failed setting must not let a partially configured
                // connection into the pool, especially before SET ROLE.
                apply_driver_options_raw(conn, &driver_options, read_only).await
            })
        })
        .connect_with(options);

    let pool = bounded_connect(&spec.host, spec.port, spec.connect_timeout, build).await?;

    // A password can rotate independently of the profile. An uncached
    // one-checkout pool prevents an old secret surviving a later acquisition.
    if !reusable {
        return Ok(pool);
    }
    // Store in cache. If another task raced us, prefer its pool and close ours
    // so we do not leak connections.
    {
        let mut cache = POOL_CACHE.lock().expect("pg pool cache poisoned");
        if let Some(existing) = cache.get(&id) {
            let winner = existing.clone();
            tokio::spawn(async move { pool.close().await });
            return Ok(winner);
        }
        cache.insert(id, pool.clone());
    }

    Ok(pool)
}

/// A checked-out session. A routed connection is used once so a later
/// request can re-evaluate the server role, host order and password file.
pub(crate) enum Checkout {
    Pooled(PoolConnection<Postgres>),
    Routed(PgConnection),
}

impl std::ops::Deref for Checkout {
    type Target = PgConnection;
    fn deref(&self) -> &PgConnection {
        match self {
            Self::Pooled(c) => c,
            Self::Routed(c) => c,
        }
    }
}
impl std::ops::DerefMut for Checkout {
    fn deref_mut(&mut self) -> &mut PgConnection {
        match self {
            Self::Pooled(c) => c,
            Self::Routed(c) => c,
        }
    }
}

impl Checkout {
    pub(super) fn detach(self) -> PgConnection {
        match self {
            Self::Pooled(c) => c.detach(),
            Self::Routed(c) => c,
        }
    }
}

pub(crate) async fn connect(connection: &StoredConnection) -> Result<Checkout, String> {
    if let StoredConnection::PostgreSQL(pg) = connection {
        if pg
            .driver_options
            .as_ref()
            .is_some_and(super::connect_spec::selects_host)
        {
            super::connect_spec::validate_pool(pg)?;
            return routed::checkout(&ResolvedPostgresConnectSpec::from_postgres(pg))
                .await
                .map(Checkout::Routed);
        }
    }
    let pool = pool_for(connection).await?;
    pool.acquire()
        .await
        .map(Checkout::Pooled)
        .map_err(|error| error.to_string())
}

/// Await a connect future under the connection's deadline, mapping both
/// the timeout and the driver error to the user-facing message.
///
/// ADR-0006 `connect_timeout_ms`. `PgConnectOptions` has no connect
/// deadline of its own, so the bound is a wrapper around the initial
/// handshake — which is the hang users actually hit (an unreachable
/// host otherwise waits on the OS TCP timeout, minutes on some
/// platforms). Deliberately *not* mapped to sqlx's `acquire_timeout`:
/// that also covers waiting for a free slot on a saturated pool, so a
/// short connect deadline would start failing healthy queries.
async fn bounded_connect<T>(
    host: &str,
    port: u16,
    limit: Option<std::time::Duration>,
    connect: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, String> {
    let result = match limit {
        Some(limit) => tokio::time::timeout(limit, connect).await.map_err(|_| {
            format!(
                "Connection to {host}:{port} timed out after {} ms. \
                 Raise the connect timeout in the connection's advanced options, \
                 or check that the host is reachable.",
                limit.as_millis()
            )
        })?,
        None => connect.await,
    };
    result.map_err(|error| crate::dispatch::friendly_sqlx_error(error, host, port))
}

/// Evict a connection's pool from the cache. Called when the connection
/// is saved (credentials/config may have changed) or deleted.
pub fn drop_pool(connection_id: &str) {
    let mut cache = POOL_CACHE.lock().expect("pg pool cache poisoned");
    if let Some(pool) = cache.remove(connection_id) {
        // Close the pool asynchronously — existing checked-out
        // connections finish their work, but no new ones are issued.
        tokio::spawn(async move { pool.close().await });
    }
}

/// ADR-0006: apply the post-connect SET statements that mirror the
/// driver knobs. Returns `sqlx::Error` for use inside the pool's
/// `after_connect` callback.
async fn apply_driver_options_raw(
    conn: &mut PgConnection,
    options: &crate::types::PgDriverOptions,
    read_only: bool,
) -> Result<(), sqlx::Error> {
    for statement in super::options::driver_option_sql(options, read_only) {
        sqlx::query(&statement).execute(&mut *conn).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PgDriverOptions, PgStoredConnection};
    use sqlx::ConnectOptions as _;

    fn probe(connection_id: &str) -> StoredConnection {
        StoredConnection::PostgreSQL(PgStoredConnection {
            id: connection_id.into(),
            name: "probe".into(),
            database: "postgres".into(),
            host: "127.0.0.1".into(),
            port: 1,
            user: "postgres".into(),
            password: String::new(),
            role: String::new(),
            environment: Default::default(),
            safe_mode: Default::default(),
            read_only: false,
            last_activity_at: None,
            organization: Default::default(),
            ssl: false,
            tls_options: None,
            driver_options: Some(PgDriverOptions {
                connect_timeout_ms: Some(100),
                ..Default::default()
            }),
            ssh_tunnel: Default::default(),
        })
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pool_reads_exactly_one_file_login_again_on_each_request() {
        let StoredConnection::PostgreSQL(mut pg) = probe("pool-passfile") else {
            unreachable!()
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        pg.driver_options.as_mut().unwrap().passfile =
            Some(file.path().to_str().unwrap().to_owned());
        for password in ["original", "rotated"] {
            std::fs::write(
                file.path(),
                format!("wrong:*:*:*:wrong\n127.0.0.1:1:postgres:postgres:{password}"),
            )
            .unwrap();
            let spec = crate::postgres::connect_spec::pool_spec(&pg).await.unwrap();
            assert_eq!(spec.password, password);
            assert!(pg.password.is_empty());
        }
        file.close().unwrap();
        assert!(crate::postgres::connect_spec::pool_spec(&pg).await.is_err());
    }

    #[test]
    fn both_drivers_send_the_application_name_in_the_startup_packet() {
        let mut spec = ResolvedPostgresConnectSpec::from_connection(&probe("application")).unwrap();
        let name = "analytics; O'Brien";
        spec.driver_options.application_name = Some(name.into());
        assert_eq!(
            build_connect_options(&spec).get_application_name(),
            Some(name)
        );
        assert_eq!(spec.tokio_config().get_application_name(), Some(name));
    }

    #[test]
    fn pooled_options_do_not_inherit_postgres_credentials_tls_or_options() {
        const CHILD: &str = "DBUNK_TEST_AMBIENT_POOL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "postgres::pool::tests::pooled_options_do_not_inherit_postgres_credentials_tls_or_options",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("PGPASSWORD", "ambient-password")
                .env("PGPASSFILE", "/ambient/pgpass")
                .env("PGOPTIONS", "-c role=ambient_role")
                .env("PGSSLCERT", "/ambient/client.crt")
                .env("PGSSLKEY", "/ambient/client.key")
                .env("PGSSLROOTCERT", "/ambient/root.crt")
                .status()
                .expect("run isolated ambient-environment regression test");
            assert!(status.success(), "isolated regression test failed");
            return;
        }

        assert_eq!(
            std::env::var("PGPASSWORD").as_deref(),
            Ok("ambient-password")
        );

        let StoredConnection::PostgreSQL(pg) = probe("ambient-pool") else {
            unreachable!()
        };
        // The app runs this once from `run()` before any worker thread; the
        // re-exec'd child for this test never enters `run()`.
        super::super::tls::prepare_sqlx_environment();
        let options = build_connect_options(&ResolvedPostgresConnectSpec::from_postgres(&pg));
        for key in super::super::tls::SQLX_INHERITED_OVERRIDES {
            assert!(
                std::env::var_os(key).is_none(),
                "{key} was not neutralized before option construction"
            );
        }
        let url = options.to_url_lossy();
        let debug = format!("{options:?}");

        assert_ne!(url.password(), Some("ambient-password"));
        assert!(debug.contains("password: Some(\"\")"), "{debug}");
        assert_eq!(options.get_options(), None);
        for ambient in [
            "ambient-password",
            "/ambient/pgpass",
            "ambient_role",
            "/ambient/client.crt",
            "/ambient/client.key",
            "/ambient/root.crt",
        ] {
            assert!(!debug.contains(ambient), "inherited {ambient}: {debug}");
        }
    }
}
