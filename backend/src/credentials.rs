//! App-wide credential storage.
//!
//! Per ADR-0003 dbunk supports three credential storage modes:
//!
//! - **Keychain** — OS keychain, one shared blob (see `keychain.rs`).
//! - **Encrypted SQLite** — `~/.config/dbunk/dbunk.sqlite::credentials`,
//!   passwords encrypted at rest with AES-256-GCM. The key derives from
//!   a user password via Argon2id and lives in process memory after
//!   `unlock`.
//! - **Plain SQLite** — same table, passwords stored as-is.
//!
//! ## Shape: [`CredentialBackend`] enum-with-methods
//!
//! Each mode is a variant with its own per-mode I/O struct
//! ([`KeychainBackend`], [`PlainSqliteBackend`],
//! [`EncryptedSqliteBackend`]). The variant's `impl` owns the per-mode
//! logic; the enum's methods are a 3-arm dispatch. Public functions
//! (`read_all`, `write_all`, `upsert`, …) construct a backend via
//! [`backend_for`] and delegate.
//!
//! ## Storage topology
//!
//! Three modes, **two** physical storage areas:
//!
//! - The OS keychain (independent).
//! - The SQLite `credentials` table (shared by Plain + Encrypted).
//!
//! The legacy [`clear_inactive_storage`] policy encodes this: when the active mode is
//! Keychain, we clear the SQLite credentials table; when the active
//! mode is either SQLite mode, we clear the keychain. We do NOT iterate
//! "every other mode and call `clear()`" because Plain and Encrypted
//! share rows — that would wipe what we just wrote. SQLite-only fixture
//! contexts never clean up Keychain; their lifecycle changes use one SQLite
//! transaction, including settings and the encryption verifier.
//!
//! ## Profile-local state
//!
//! [`Context`] binds one SQLite pool, Keychain store, encryption key, decoded
//! cache and mutation lock. Callers must carry that context across background
//! jobs and cleanup; there is no ambient credential state.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::{rngs::OsRng, RngCore};
use sqlx::SqlitePool;

use crate::{
    keychain, storage, BastionAuthMethod, CredentialStorageMode, SecretChange, SshTunnelConfig,
    StoredConnection,
};

mod native;
#[cfg(feature = "isolated-profile")]
pub(crate) mod native_connections;
mod sqlite;
pub(crate) mod sqlite_attachments;

const SETTING_ONBOARDING_COMPLETED: &str = "onboardingCompleted";
const SETTING_CREDENTIAL_STORAGE_MODE: &str = "credentialStorageMode";
const KDF_NAME: &str = "argon2id-v1";
const VERIFIER_TEXT: &[u8] = b"dbunk-credential-verifier-v1";
const BASTION_SECRET_NAMESPACE: &str = "bastion-secret";
const PASSWORD_AUTH_SLOTS: &[&str] = &["password"];
const PRIVATE_KEY_PATH_AUTH_SLOTS: &[&str] = &["passphrase"];
const PRIVATE_KEY_CONTENT_AUTH_SLOTS: &[&str] = &["privateKeyContent", "passphrase"];

const ALL_MODES: [CredentialStorageMode; 3] = [
    CredentialStorageMode::Keychain,
    CredentialStorageMode::PlainSqlite,
    CredentialStorageMode::EncryptedSqlite,
];

/// Secret-bearing state stays behind the backend boundary. Clones used by jobs
/// retain the same pool, cache and mutation lock for the lifetime of the profile.
pub(crate) struct Context {
    pool: SqlitePool,
    keychain: Arc<keychain::Store>,
    session_key: Mutex<Option<[u8; 32]>>,
    password_cache: Mutex<PasswordCache>,
    mutation_lock: tokio::sync::Mutex<()>,
    lifecycle: LifecyclePolicy,
}

/// Decoded secrets for the active mode. `entries == None` means "not loaded";
/// an empty map is a valid loaded store. Every publish or invalidation bumps
/// `generation`, so a reader that loaded from the backend without holding the
/// mutation lock can only fill the cache if no mutation happened meanwhile.
#[derive(Default)]
struct PasswordCache {
    generation: u64,
    entries: Option<HashMap<String, String>>,
}

impl Context {
    fn cache(&self) -> std::sync::MutexGuard<'_, PasswordCache> {
        self.password_cache
            .lock()
            .expect("credential password cache poisoned")
    }

    /// Records the authoritative post-mutation secrets.
    fn publish_cache(&self, entries: HashMap<String, String>) {
        let mut cache = self.cache();
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries = Some(entries);
    }

    /// Forces the next cached read to load from the backend.
    fn invalidate_cache(&self) {
        let mut cache = self.cache();
        cache.generation = cache.generation.wrapping_add(1);
        cache.entries = None;
    }

    /// Returns the cached entries, or the generation a backend load must match.
    fn cached(&self) -> Result<HashMap<String, String>, u64> {
        let cache = self.cache();
        cache.entries.clone().ok_or(cache.generation)
    }

    /// Fills only if nothing was published or invalidated since `generation`.
    fn fill_cache(&self, generation: u64, entries: &HashMap<String, String>) -> bool {
        let mut cache = self.cache();
        if cache.generation != generation || cache.entries.is_some() {
            return false;
        }
        cache.entries = Some(entries.clone());
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LifecyclePolicy {
    Legacy,
    SqliteOnly,
    Native,
}

impl Context {
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Native profiles require an explicitly reviewed SSH host key before any
    /// route authenticates; legacy Tauri keeps trust-on-first-use.
    pub(crate) fn requires_trusted_host_keys(&self) -> bool {
        self.lifecycle == LifecyclePolicy::Native
    }

    pub(crate) fn legacy(pool: SqlitePool) -> Arc<Self> {
        Self::new(pool, keychain::legacy(), LifecyclePolicy::Legacy)
    }

    #[cfg(any(test, feature = "isolated-profile"))]
    pub(crate) fn fixture(pool: SqlitePool) -> Arc<Self> {
        Self::new(pool, keychain::disabled(), LifecyclePolicy::SqliteOnly)
    }

    #[cfg(feature = "isolated-profile")]
    pub(crate) fn development(pool: SqlitePool, namespace: uuid::Uuid) -> Arc<Self> {
        Self::new(pool, keychain::isolated(namespace), LifecyclePolicy::Native)
    }

    fn new(
        pool: SqlitePool,
        keychain: Arc<keychain::Store>,
        lifecycle: LifecyclePolicy,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            keychain,
            lifecycle,
            session_key: Mutex::new(None),
            password_cache: Mutex::new(PasswordCache::default()),
            mutation_lock: tokio::sync::Mutex::new(()),
        })
    }
}

/// Hold across external read-modify-write sequences (bastion secret saves).
pub async fn mutation_guard(context: &Context) -> tokio::sync::MutexGuard<'_, ()> {
    context.mutation_lock.lock().await
}

// ---------------------------------------------------------------------------
// App-settings shims (onboarding flag + active mode)
// ---------------------------------------------------------------------------

/// Onboarding must not overwrite an inconsistent or partially populated store.
/// Only an explicit reset may discard existing secrets in a SQLite-only profile.
pub(crate) async fn ensure_onboarding_empty(context: &Context) -> Result<(), String> {
    let flag = storage::get_setting(&context.pool, SETTING_ONBOARDING_COMPLETED).await?;
    if !matches!(flag.as_deref(), None | Some("false")) {
        return Err("Credential onboarding state is not empty; profile preserved".into());
    }
    let populated: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM credentials) OR EXISTS(SELECT 1 FROM credential_verifier)",
    )
    .fetch_one(&context.pool)
    .await
    .map_err(|error| error.to_string())?;
    if populated {
        return Err(
            "Unconfigured profile contains credentials; reset explicitly or recover the profile"
                .into(),
        );
    }
    Ok(())
}

pub async fn onboarding_completed(pool: &SqlitePool) -> Result<bool, String> {
    Ok(storage::get_setting(pool, SETTING_ONBOARDING_COMPLETED)
        .await?
        .as_deref()
        == Some("true"))
}

pub async fn credential_mode(pool: &SqlitePool) -> Result<Option<CredentialStorageMode>, String> {
    let Some(value) = storage::get_setting(pool, SETTING_CREDENTIAL_STORAGE_MODE).await? else {
        return Ok(None);
    };
    parse_mode(&value).map(Some)
}

pub async fn set_credential_mode(
    pool: &SqlitePool,
    mode: CredentialStorageMode,
) -> Result<(), String> {
    storage::set_setting(pool, SETTING_CREDENTIAL_STORAGE_MODE, mode.as_str()).await
}

pub async fn mark_onboarding_completed(pool: &SqlitePool) -> Result<(), String> {
    storage::set_setting(pool, SETTING_ONBOARDING_COMPLETED, "true").await
}

fn parse_mode(value: &str) -> Result<CredentialStorageMode, String> {
    match value {
        "keychain" => Ok(CredentialStorageMode::Keychain),
        "encrypted-sqlite" => Ok(CredentialStorageMode::EncryptedSqlite),
        "plain-sqlite" => Ok(CredentialStorageMode::PlainSqlite),
        _ => Err(format!("unknown credential storage mode '{value}'")),
    }
}

/// Test-only: drop the in-memory session key and cache so encrypted-
/// mode paths exercise their locked behavior from other modules' tests.
#[cfg(test)]
pub(crate) fn lock_for_tests(context: &Context) {
    *context
        .session_key
        .lock()
        .expect("credential session key poisoned") = None;
    context.invalidate_cache();
}

pub fn is_unlocked(context: &Context) -> bool {
    context
        .session_key
        .lock()
        .expect("credential session key poisoned")
        .is_some()
}

// ---------------------------------------------------------------------------
// Credential backends
// ---------------------------------------------------------------------------

/// One of the three credential storage backends. Constructed via
/// [`backend_for`]. Variants own their per-mode state; the enum methods
/// are a 3-arm dispatch.
pub(crate) enum CredentialBackend {
    Keychain(KeychainBackend),
    PlainSqlite(PlainSqliteBackend),
    EncryptedSqlite(EncryptedSqliteBackend),
}

impl CredentialBackend {
    async fn read_all(&self) -> Result<HashMap<String, String>, String> {
        match self {
            Self::Keychain(b) => b.read_all().await,
            Self::PlainSqlite(b) => b.read_all().await,
            Self::EncryptedSqlite(b) => b.read_all().await,
        }
    }

    async fn write_all(&self, credentials: &HashMap<String, String>) -> Result<(), String> {
        match self {
            Self::Keychain(b) => b.write_all(credentials).await,
            Self::PlainSqlite(b) => b.write_all(credentials).await,
            Self::EncryptedSqlite(b) => b.write_all(credentials).await,
        }
    }
}

/// OS-keychain credential storage. Backend-wrapper over `keychain.rs`'s
/// single-blob shape (ADR-0003, retained as a backend by ADR-0003).
pub(crate) struct KeychainBackend {
    store: Arc<keychain::Store>,
}

impl KeychainBackend {
    async fn read_all(&self) -> Result<HashMap<String, String>, String> {
        keychain::load(&self.store).await
    }

    async fn write_all(&self, credentials: &HashMap<String, String>) -> Result<(), String> {
        keychain::replace(&self.store, credentials.clone()).await
    }
}

/// SQLite-backed plaintext credential storage. Same `credentials`
/// table as [`EncryptedSqliteBackend`]; difference is whether
/// `password_value` carries plaintext or AES-GCM ciphertext.
pub(crate) struct PlainSqliteBackend {
    pool: SqlitePool,
}

impl PlainSqliteBackend {
    async fn read_all(&self) -> Result<HashMap<String, String>, String> {
        let rows = storage::read_sqlite_credentials(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|(id, _, password)| (id, password))
            .collect())
    }

    async fn write_all(&self, credentials: &HashMap<String, String>) -> Result<(), String> {
        sqlite::replace(&self.pool, credentials, None).await
    }
}

/// SQLite-backed encrypted credential storage. AES-256-GCM with a
/// per-credential random nonce; the key is derived from a user
/// password via Argon2id and held in the profile context. The key is
/// resolved at construction time via [`backend_for`]; when locked,
/// `key` is `None` and read/write surface "Credential storage is
/// locked".
pub(crate) struct EncryptedSqliteBackend {
    pool: SqlitePool,
    key: Option<[u8; 32]>,
}

impl EncryptedSqliteBackend {
    fn key(&self) -> Result<&[u8; 32], String> {
        self.key
            .as_ref()
            .ok_or_else(|| "Credential storage is locked".to_string())
    }

    async fn read_all(&self) -> Result<HashMap<String, String>, String> {
        let key = self.key()?;
        let rows = storage::read_sqlite_credentials(&self.pool).await?;
        let mut map = HashMap::new();
        for (id, nonce, ciphertext) in rows {
            let nonce = nonce.ok_or_else(|| format!("Missing nonce for credential '{id}'"))?;
            map.insert(id, decrypt_text(key, &nonce, &ciphertext)?);
        }
        Ok(map)
    }

    async fn write_all(&self, credentials: &HashMap<String, String>) -> Result<(), String> {
        sqlite::replace(&self.pool, credentials, Some(self.key()?)).await
    }
}

/// Resolve a backend for the given mode. Always infallible: the
/// EncryptedSqlite backend constructs with whatever session key
/// currently exists (or `None` if locked), and surfaces the "locked"
/// error from its read/write methods. This lets cross-backend
/// cleanup (`clear_inactive_storage`) run even when encrypted mode
/// can't be read — clearing the SQLite credentials table needs no
/// key.
fn backend_for(mode: CredentialStorageMode, context: &Context) -> CredentialBackend {
    let pool = &context.pool;
    match mode {
        CredentialStorageMode::Keychain => CredentialBackend::Keychain(KeychainBackend {
            store: context.keychain.clone(),
        }),
        CredentialStorageMode::PlainSqlite => {
            CredentialBackend::PlainSqlite(PlainSqliteBackend { pool: pool.clone() })
        }
        CredentialStorageMode::EncryptedSqlite => {
            CredentialBackend::EncryptedSqlite(EncryptedSqliteBackend {
                pool: pool.clone(),
                key: context
                    .session_key
                    .lock()
                    .expect("credential session key poisoned")
                    .as_ref()
                    .copied(),
            })
        }
    }
}

/// Clear the storage areas the active mode doesn't own.
///
/// Three modes share **two** physical storage areas: the OS keychain
/// (independent) and the SQLite `credentials` table (shared by Plain
/// + Encrypted). Switching to Keychain means clearing the SQLite
///   table once. Switching to either SQLite mode means clearing the
///   keychain — and **not** also clearing SQLite, since `write_all`
///   already overwrites the table.
///
/// This is the single place encoding that topology. Iterating
/// `ALL_MODES.filter(!= active)` and calling `clear()` per-mode
/// would wipe what `write_all` just wrote.
async fn clear_inactive_storage(
    active: CredentialStorageMode,
    context: &Context,
) -> Result<(), String> {
    let pool = &context.pool;
    match active {
        CredentialStorageMode::Keychain => storage::clear_sqlite_credentials(pool).await,
        CredentialStorageMode::PlainSqlite | CredentialStorageMode::EncryptedSqlite => {
            if context.lifecycle != LifecyclePolicy::Legacy {
                Ok(())
            } else {
                keychain::replace(&context.keychain, HashMap::new()).await
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Public surface — orchestration
// ---------------------------------------------------------------------------

pub async fn read_all(
    context: &Context,
    mode: CredentialStorageMode,
) -> Result<HashMap<String, String>, String> {
    native::ensure_settled(context).await?;
    backend_for(mode, context).read_all().await
}

pub async fn write_all(
    context: &Context,
    mode: CredentialStorageMode,
    credentials: &HashMap<String, String>,
) -> Result<(), String> {
    native::ensure_settled(context).await?;
    // A failed backend write leaves the active store unchanged (SQLite rolls
    // back; the Keychain store keeps its previous blob), so the cache stays.
    backend_for(mode, context).write_all(credentials).await?;
    if let Err(error) = clear_inactive_storage(mode, context).await {
        // The active store already holds `credentials`; drop the old view.
        context.invalidate_cache();
        return Err(error);
    }
    context.publish_cache(credentials.clone());
    Ok(())
}

pub async fn upsert(
    context: &Context,
    mode: CredentialStorageMode,
    connection: &StoredConnection,
) -> Result<(), String> {
    if matches!(connection, StoredConnection::SQLite(c) if !c.options.sqlcipher) {
        return Ok(());
    }
    let _guard = context.mutation_lock.lock().await;
    let mut all = read_all_cached(context, mode).await?;
    if connection.password().is_empty() {
        all.remove(connection.id());
    } else {
        all.insert(
            connection.id().to_string(),
            connection.password().to_string(),
        );
    }
    write_all(context, mode, &all).await
}

pub async fn delete(
    context: &Context,
    mode: CredentialStorageMode,
    connection_id: &str,
) -> Result<(), String> {
    let _guard = context.mutation_lock.lock().await;
    // Read the backend, not the cache: a partially failed `upsert`
    // (backend written, cache not yet updated) must still be
    // reversible by id — the managed-server rollback relies on it.
    let mut all = read_all(context, mode).await?;
    let before = all.len();
    sqlite_attachments::remove(connection_id, &mut all);
    all.remove(&sentinel_secret_id(connection_id));
    all.remove(&keystore_secret_id(connection_id));
    all.remove(connection_id);
    if all.len() == before {
        return Ok(());
    }
    write_all(context, mode, &all).await
}

pub(crate) fn keystore_secret_id(id: &str) -> String {
    format!("sql-keystore:{id}")
}
pub(crate) fn hydrate_keystore(
    connection: &mut StoredConnection,
    secrets: &std::collections::HashMap<String, String>,
) {
    if let StoredConnection::SqlServer(c) = connection {
        if c.options.sql_keystore.is_some() {
            c.sql_keystore_password = secrets
                .get(&keystore_secret_id(&c.id))
                .cloned()
                .unwrap_or_default();
        }
    }
}

pub(crate) fn sentinel_secret_id(id: &str) -> String {
    format!("redis-sentinel:{id}")
}

pub(crate) fn hydrate_sentinel(
    connection: &mut StoredConnection,
    secrets: &std::collections::HashMap<String, String>,
) {
    if let StoredConnection::Redis(c) = connection {
        if c.options.redis_sentinel.is_some() {
            c.sentinel_password = secrets
                .get(&sentinel_secret_id(&c.id))
                .cloned()
                .unwrap_or_default();
        }
    }
}

pub fn bastion_secret_id(bastion_id: &str, slot: &str) -> String {
    format!("{BASTION_SECRET_NAMESPACE}:{bastion_id}:{slot}")
}

pub(crate) struct BastionSecretPatch {
    pub bastion_id: String,
    pub auth_method: BastionAuthMethod,
    pub password: SecretChange,
    pub private_key_content: SecretChange,
    pub passphrase: SecretChange,
}

pub async fn read_bastion_secret(
    context: &Context,
    mode: CredentialStorageMode,
    bastion_id: &str,
    slot: &str,
) -> Result<Option<String>, String> {
    let all = read_all_cached(context, mode).await?;
    Ok(all.get(&bastion_secret_id(bastion_id, slot)).cloned())
}

pub fn apply_bastion_secret_patch(
    mut all: HashMap<String, String>,
    patch: &BastionSecretPatch,
) -> HashMap<String, String> {
    apply_secret_change(&mut all, &patch.bastion_id, "password", &patch.password);
    apply_secret_change(
        &mut all,
        &patch.bastion_id,
        "privateKeyContent",
        &patch.private_key_content,
    );
    apply_secret_change(&mut all, &patch.bastion_id, "passphrase", &patch.passphrase);

    let keep = match patch.auth_method {
        BastionAuthMethod::Password => PASSWORD_AUTH_SLOTS,
        BastionAuthMethod::PrivateKeyPath => PRIVATE_KEY_PATH_AUTH_SLOTS,
        BastionAuthMethod::PrivateKeyContent => PRIVATE_KEY_CONTENT_AUTH_SLOTS,
    };
    let prefix = format!("{BASTION_SECRET_NAMESPACE}:{}:", patch.bastion_id);
    all.retain(|key, _| {
        let Some(slot) = key.strip_prefix(&prefix) else {
            return true;
        };
        keep.contains(&slot)
    });
    all
}

fn apply_secret_change(
    all: &mut HashMap<String, String>,
    bastion_id: &str,
    slot: &str,
    change: &SecretChange,
) {
    let key = bastion_secret_id(bastion_id, slot);
    match change {
        SecretChange::Keep => {}
        SecretChange::Set { value } => {
            all.insert(key, value.to_string());
        }
        SecretChange::Clear => {
            all.remove(&key);
        }
    }
}

pub fn bastion_secret_present(all: &HashMap<String, String>, bastion_id: &str, slot: &str) -> bool {
    all.get(&bastion_secret_id(bastion_id, slot))
        .is_some_and(|value| !value.trim().is_empty())
}

pub async fn delete_bastion_secrets(
    context: &Context,
    mode: CredentialStorageMode,
    bastion_id: &str,
) -> Result<(), String> {
    let _guard = context.mutation_lock.lock().await;
    let mut all = read_all_cached(context, mode).await?;
    let prefix = format!("{BASTION_SECRET_NAMESPACE}:{bastion_id}:");
    let before = all.len();
    all.retain(|key, _| !key.starts_with(&prefix));
    if all.len() == before {
        return Ok(());
    }
    write_all(context, mode, &all).await
}

pub async fn hydrate(
    context: &Context,
    mode: CredentialStorageMode,
    connection: &mut StoredConnection,
) -> Result<(), String> {
    if matches!(connection, StoredConnection::SQLite(c) if !c.options.sqlcipher && !c.options.sqlite_attachments.iter().any(crate::SqliteAttachment::needs_key))
    {
        connection.set_password(String::new());
        return Ok(());
    }
    let all = read_all_cached(context, mode).await?;
    let id = connection.id().to_string();
    if let StoredConnection::SQLite(c) = connection {
        sqlite_attachments::hydrate(&id, &mut c.options.sqlite_attachments, &all)?;
        if !c.options.sqlcipher {
            c.password.clear();
            return Ok(());
        }
    }
    connection.set_password(all.get(&id).cloned().unwrap_or_default());
    hydrate_keystore(connection, &all);
    hydrate_sentinel(connection, &all);
    Ok(())
}

#[cfg(feature = "isolated-profile")]
pub(crate) fn external_postgres_login(connection: &StoredConnection) -> bool {
    matches!(connection,StoredConnection::PostgreSQL(pg) if pg.driver_options.as_ref().is_some_and(|o|o.kerberos_service.is_some() || o.passfile.is_some()))
}

/// Reusing a stored password is safe only while the caller-controlled
/// connection still targets the same authentication boundary. Cosmetic,
/// policy, and database-name edits may vary; endpoint and transport edits
/// require the caller to provide the password explicitly.
pub(crate) fn destination_matches(supplied: &StoredConnection, stored: &StoredConnection) -> bool {
    if supplied.id() != stored.id()
        || supplied.host().trim() != stored.host().trim()
        || supplied.effective_port() != stored.effective_port()
        || supplied.user() != stored.user()
        || supplied.ssh_tunnel().map(SshTunnelConfig::normalized)
            != stored.ssh_tunnel().map(SshTunnelConfig::normalized)
    {
        return false;
    }

    // Session tuning (timeouts, consistency, cache sizes) does not
    // change who receives credentials. Identity and routing choices do.
    if let (Some(a), Some(b)) = (supplied.adapter_options(), stored.adapter_options()) {
        if a.tls_min_version != b.tls_min_version
            || a.tls_max_version != b.tls_max_version
            || a.ca_path != b.ca_path
            || a.client_cert != b.client_cert
            || a.client_key != b.client_key
            || a.server_name != b.server_name
            || a.tunnel_server_name != b.tunnel_server_name
            || a.mysql_hosts != b.mysql_hosts
            || a.mysql_balance_hosts != b.mysql_balance_hosts
            || a.mysql_target != b.mysql_target
            || a.local_dc != b.local_dc
            || a.cassandra_routing != b.cassandra_routing
            || a.cassandra_peers != b.cassandra_peers
            || a.cassandra_bundle != b.cassandra_bundle
            || a.cassandra_bundle_sha256 != b.cassandra_bundle_sha256
            || a.sql_strict != b.sql_strict
            || a.sql_vault_key != b.sql_vault_key
            || a.sql_vault_tenant != b.sql_vault_tenant
            || a.sql_vault_identity != b.sql_vault_identity
            || a.sql_enclave_hgs != b.sql_enclave_hgs
            || a.sql_keystore != b.sql_keystore
            || a.sql_keystore_sha256 != b.sql_keystore_sha256
            || a.sql_key_alias != b.sql_key_alias
            || a.cassandra_seeds_only != b.cassandra_seeds_only
            || a.redis_cluster != b.redis_cluster
            || a.redis_sentinel_user != b.redis_sentinel_user
            || a.clickhouse_native != b.clickhouse_native
            || a.sqlcipher != b.sqlcipher
            || a.sqlite_extensions != b.sqlite_extensions
            || a.cipher_raw_key != b.cipher_raw_key
            || a.mysql_socket != b.mysql_socket
            || a.mysql_tls != b.mysql_tls
            || a.mysql_clear_password != b.mysql_clear_password
            || a.mysql_no_key_retrieval != b.mysql_no_key_retrieval
            || a.mysql_server_key != b.mysql_server_key
            || a.mysql_server_key_sha256 != b.mysql_server_key_sha256
            || a.aad_token != b.aad_token
            || a.sql_kerberos != b.sql_kerberos
            || a.sql_azure_cli != b.sql_azure_cli
            || a.sql_managed_identity != b.sql_managed_identity
            || a.sql_azure_redirect != b.sql_azure_redirect
            || a.redis_sentinel != b.redis_sentinel
            || a.redis_peers != b.redis_peers
        {
            return false;
        }
    }

    match (supplied, stored) {
        (StoredConnection::PostgreSQL(a), StoredConnection::PostgreSQL(b)) => {
            a.driver_options
                .as_ref()
                .and_then(|o| o.alternate_hosts.as_ref())
                == b.driver_options
                    .as_ref()
                    .and_then(|o| o.alternate_hosts.as_ref())
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.channel_binding.as_ref())
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.channel_binding.as_ref())
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.ssl_negotiation.as_deref())
                    .unwrap_or("postgres")
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.ssl_negotiation.as_deref())
                        .unwrap_or("postgres")
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.ssl_min_protocol_version.as_deref())
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.ssl_min_protocol_version.as_deref())
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.ssl_max_protocol_version.as_deref())
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.ssl_max_protocol_version.as_deref())
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.passfile.as_deref())
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.passfile.as_deref())
                && a.driver_options
                    .as_ref()
                    .and_then(|o| o.kerberos_service.as_deref())
                    == b.driver_options
                        .as_ref()
                        .and_then(|o| o.kerberos_service.as_deref())
                && a.driver_options.as_ref().is_some_and(|o| o.gss_encryption)
                    == b.driver_options.as_ref().is_some_and(|o| o.gss_encryption)
                && crate::postgres::tls::ResolvedTls::from_postgres(a)
                    == crate::postgres::tls::ResolvedTls::from_postgres(b)
        }
        (StoredConnection::MySQL(a), StoredConnection::MySQL(b)) => a.ssl == b.ssl,
        (StoredConnection::ClickHouse(a), StoredConnection::ClickHouse(b)) => {
            a.use_https == b.use_https && a.url_path == b.url_path
        }
        (StoredConnection::SqlServer(a), StoredConnection::SqlServer(b))
        | (StoredConnection::Cassandra(a), StoredConnection::Cassandra(b)) => {
            a.use_tls == b.use_tls && a.verify_tls_cert == b.verify_tls_cert
        }
        (StoredConnection::Redis(a), StoredConnection::Redis(b)) => {
            a.use_tls == b.use_tls && a.verify_tls_cert == b.verify_tls_cert
        }
        (StoredConnection::SQLite(a), StoredConnection::SQLite(b)) => {
            !a.options.sqlcipher || a.database == b.database
        }
        _ => false,
    }
}

/// Initial onboarding setup. Clears every storage area to a clean
/// slate, sets up mode-specific session state (verifier + key for
/// Encrypted; clear verifier + key for the others), and records the
/// chosen mode + onboarding-complete flag.
pub async fn configure(
    context: &Context,
    mode: CredentialStorageMode,
    password: Option<&str>,
) -> Result<(), String> {
    if context.lifecycle == LifecyclePolicy::Native {
        return native::configure(context, mode, password).await;
    }
    if context.lifecycle == LifecyclePolicy::SqliteOnly {
        return sqlite::configure(context, mode, password).await;
    }
    let pool = &context.pool;
    setup_mode(context, mode, password).await?;
    // Clean every backend — onboarding has no prior credentials to
    // preserve. Iterating all_modes is safe here because we haven't
    // written anything yet.
    for backend_mode in ALL_MODES {
        let _ = clear_storage_for(backend_mode, context).await;
    }
    context.invalidate_cache();
    set_credential_mode(pool, mode).await?;
    mark_onboarding_completed(pool).await
}

pub async fn unlock(context: &Context, password: &str) -> Result<(), String> {
    let _guard = mutation_guard(context).await;
    native::ensure_settled(context).await?;
    let pool = &context.pool;
    let key = verify_password(pool, password).await?;
    *context
        .session_key
        .lock()
        .expect("credential session key poisoned") = Some(key);
    context.invalidate_cache();
    Ok(())
}

pub async fn reset(context: &Context) -> Result<(), String> {
    if context.lifecycle == LifecyclePolicy::Native {
        return native::reset(context).await;
    }
    if context.lifecycle == LifecyclePolicy::SqliteOnly {
        return sqlite::reset(context).await;
    }
    let pool = &context.pool;
    storage::clear_sqlite_credentials(pool).await?;
    storage::clear_verifier(pool).await?;
    keychain::replace(&context.keychain, HashMap::new()).await?;
    storage::set_setting(pool, SETTING_ONBOARDING_COMPLETED, "false").await?;
    context.invalidate_cache();
    *context
        .session_key
        .lock()
        .expect("credential session key poisoned") = None;
    Ok(())
}

/// Migrate credentials from one mode to another, preserving every
/// entry. Reads the old mode in full, sets up the new mode's session
/// state, writes via the new backend, then clears whichever storage
/// areas the new mode doesn't own.
pub async fn change_mode(
    context: &Context,
    from: CredentialStorageMode,
    to: CredentialStorageMode,
    password: Option<&str>,
) -> Result<(), String> {
    if context.lifecycle == LifecyclePolicy::Native {
        return native::change_mode(context, from, to, password).await;
    }
    if context.lifecycle == LifecyclePolicy::SqliteOnly {
        return sqlite::change_mode(context, from, to, password).await;
    }
    let pool = &context.pool;
    let existing = backend_for(from, context).read_all().await?;
    setup_mode(context, to, password).await?;
    backend_for(to, context).write_all(&existing).await?;
    clear_inactive_storage(to, context).await?;
    set_credential_mode(pool, to).await
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

pub(crate) async fn read_all_cached(
    context: &Context,
    mode: CredentialStorageMode,
) -> Result<HashMap<String, String>, String> {
    native::ensure_settled(context).await?;
    let generation = match context.cached() {
        Ok(entries) => return Ok(entries),
        Err(generation) => generation,
    };
    // Loaded without the mutation lock (callers such as `upsert` already hold
    // it). A concurrent mutation bumps the generation, so a stale load is
    // returned to this caller only and never published to the shared cache.
    let all = read_all(context, mode).await?;
    context.fill_cache(generation, &all);
    Ok(all)
}

/// Per-mode session setup: derive verifier + cache key for
/// Encrypted; clear verifier + key for the others.
async fn setup_mode(
    context: &Context,
    mode: CredentialStorageMode,
    password: Option<&str>,
) -> Result<(), String> {
    let pool = &context.pool;
    match mode {
        CredentialStorageMode::EncryptedSqlite => {
            let password = password
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "Encryption password is required".to_string())?;
            let key = create_verifier(pool, password).await?;
            *context
                .session_key
                .lock()
                .expect("credential session key poisoned") = Some(key);
        }
        CredentialStorageMode::PlainSqlite | CredentialStorageMode::Keychain => {
            storage::clear_verifier(pool).await?;
            *context
                .session_key
                .lock()
                .expect("credential session key poisoned") = None;
        }
    }
    Ok(())
}

/// Clear the storage owned by a specific mode. Used only from
/// `configure` (clean slate). Cross-backend cleanup elsewhere goes
/// through [`clear_inactive_storage`] which knows the shared-table
/// topology.
async fn clear_storage_for(mode: CredentialStorageMode, context: &Context) -> Result<(), String> {
    let pool = &context.pool;
    match mode {
        CredentialStorageMode::Keychain => {
            keychain::replace(&context.keychain, HashMap::new()).await
        }
        CredentialStorageMode::PlainSqlite | CredentialStorageMode::EncryptedSqlite => {
            storage::clear_sqlite_credentials(pool).await
        }
    }
}

// ---------------------------------------------------------------------------
// Crypto (Argon2id KDF + AES-256-GCM)
// ---------------------------------------------------------------------------

async fn create_verifier(pool: &SqlitePool, password: &str) -> Result<[u8; 32], String> {
    let mut salt = [0u8; 16];
    OsRng.fill_bytes(&mut salt);
    let key = derive_key_off_thread(password, salt.to_vec()).await?;
    let encrypted = encrypt_text(&key, VERIFIER_TEXT)?;
    storage::write_verifier(
        pool,
        KDF_NAME,
        &B64.encode(salt),
        &encrypted.nonce,
        &encrypted.ciphertext,
    )
    .await?;
    Ok(key)
}

async fn verify_password(pool: &SqlitePool, password: &str) -> Result<[u8; 32], String> {
    let Some((kdf, salt, nonce, ciphertext)) = storage::read_verifier(pool).await? else {
        return Err("No encrypted credential verifier is configured".to_string());
    };
    if kdf != KDF_NAME {
        return Err(format!("Unsupported credential KDF '{kdf}'"));
    }
    let salt = B64.decode(salt).map_err(|error| error.to_string())?;
    let key = derive_key_off_thread(password, salt).await?;
    let verifier = decrypt_bytes(&key, &nonce, &ciphertext)?;
    if verifier != VERIFIER_TEXT {
        return Err("Incorrect credential password".to_string());
    }
    Ok(key)
}

/// Argon2id deliberately costs tens of milliseconds of CPU and ~19 MiB. Async
/// callers run it on Tokio's blocking pool so runtime workers stay responsive.
async fn derive_key_off_thread(password: &str, salt: Vec<u8>) -> Result<[u8; 32], String> {
    let password = password.to_owned();
    tokio::task::spawn_blocking(move || derive_key(&password, &salt))
        .await
        .map_err(|_| "Credential key derivation did not complete; retry".to_string())?
}

fn derive_key(password: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let params = Params::new(19_456, 2, 1, Some(32)).map_err(|error| error.to_string())?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|error| error.to_string())?;
    Ok(key)
}

struct EncryptedText {
    nonce: String,
    ciphertext: String,
}

fn encrypt_text(key: &[u8; 32], plaintext: &[u8]) -> Result<EncryptedText, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|error| error.to_string())?;
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|error| error.to_string())?;
    Ok(EncryptedText {
        nonce: B64.encode(nonce_bytes),
        ciphertext: B64.encode(ciphertext),
    })
}

fn decrypt_text(key: &[u8; 32], nonce: &str, ciphertext: &str) -> Result<String, String> {
    let bytes = decrypt_bytes(key, nonce, ciphertext)?;
    String::from_utf8(bytes).map_err(|error| error.to_string())
}

fn decrypt_bytes(key: &[u8; 32], nonce: &str, ciphertext: &str) -> Result<Vec<u8>, String> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|error| error.to_string())?;
    let nonce = B64
        .decode(nonce)
        .map_err(|_| "Invalid credential nonce".to_string())?;
    if nonce.len() != 12 {
        return Err("Invalid credential nonce".into());
    }
    let ciphertext = B64.decode(ciphertext).map_err(|error| error.to_string())?;
    cipher
        .decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
        .map_err(|_| "Incorrect credential password".to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    //! Backend tests run against a tempdir SQLite pool. Keychain
    //! integration uses keyring's in-memory mock so cross-backend
    //! cleanup remains covered without requiring an OS secret-service
    //! daemon in sandboxed CI. Mode-switch credential survival is
    //! covered via the two SQLite-backed variants, which exercises
    //! the same enum dispatch + topology helper.
    //!
    //! Each fixture owns its key and password cache. Legacy Keychain tests
    //! remain serialized because they intentionally share its single entry.
    use super::*;
    use crate::storage::{open_pool, Paths};
    use tempfile::TempDir;

    async fn fixture() -> (TempDir, SqlitePool, Arc<Context>) {
        crate::configure_test_keyring();

        let dir = tempfile::tempdir().expect("tempdir");
        let paths = Paths::from_dir(dir.path().to_path_buf());
        let pool = open_pool(&paths).await.expect("open_pool");
        (dir, pool.clone(), Context::legacy(pool))
    }

    /// Seed `connections` rows for the database credential IDs we'll
    /// write. The credentials table is generic after ADR-0006, but
    /// keeping realistic parent records catches connection-storage
    /// regressions in these tests too.
    async fn seed_connections(pool: &SqlitePool, ids: &[&str]) {
        for id in ids {
            let connection = StoredConnection::PostgreSQL(crate::PgStoredConnection {
                organization: Default::default(),
                id: (*id).to_string(),
                name: format!("test {id}"),
                database: "test_db".into(),
                host: "localhost".into(),
                port: 5432,
                user: "u".into(),
                password: String::new(),
                role: "read/write".into(),
                environment: crate::Environment::default(),
                safe_mode: crate::SafeMode::default(),
                read_only: false,
                last_activity_at: None,
                ssl: true,
                tls_options: None,
                driver_options: None,
                ssh_tunnel: crate::SshTunnelConfig::default(),
            });
            storage::upsert_connection(pool, &connection)
                .await
                .expect("seed connection");
        }
    }

    fn creds(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(id, pw)| ((*id).to_string(), (*pw).to_string()))
            .collect()
    }

    fn set_session_key(context: &Context, key: [u8; 32]) {
        *context
            .session_key
            .lock()
            .expect("credential session key poisoned") = Some(key);
    }

    fn clear_session_key(context: &Context) {
        *context
            .session_key
            .lock()
            .expect("credential session key poisoned") = None;
        context.invalidate_cache();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plain_sqlite_round_trip() {
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["conn-1", "conn-2"]).await;
        let backend = backend_for(CredentialStorageMode::PlainSqlite, &context);
        let original = creds(&[("conn-1", "secret-one"), ("conn-2", "secret-two")]);
        backend.write_all(&original).await.expect("write_all");
        let roundtrip = backend.read_all().await.expect("read_all");
        assert_eq!(roundtrip, original);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn encrypted_sqlite_round_trip() {
        // Set up a fresh verifier so `read_all`'s decrypt path
        // exercises the same key that wrote the ciphertext.
        let (_dir, pool, context) = fixture().await;
        seed_connections(&pool, &["conn-1", "conn-2"]).await;
        let key = create_verifier(&pool, "correct horse battery staple")
            .await
            .expect("verifier");
        set_session_key(&context, key);
        let backend = backend_for(CredentialStorageMode::EncryptedSqlite, &context);
        let original = creds(&[("conn-1", "secret-one"), ("conn-2", "secret-two")]);
        backend.write_all(&original).await.expect("write_all");
        let roundtrip = backend.read_all().await.expect("read_all");
        assert_eq!(roundtrip, original);
        clear_session_key(&context);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn encrypted_read_fails_when_locked() {
        let (_dir, _pool, context) = fixture().await;
        clear_session_key(&context);
        let backend = backend_for(CredentialStorageMode::EncryptedSqlite, &context);
        let error = backend.read_all().await.expect_err("expected locked error");
        assert!(error.contains("locked"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn upsert_empty_password_deletes_stale_credential() {
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["conn-1"]).await;
        write_all(
            &context,
            CredentialStorageMode::PlainSqlite,
            &creds(&[("conn-1", "old-secret")]),
        )
        .await
        .expect("seed credential");

        let connection = StoredConnection::Redis(crate::RedisStoredConnection {
            sentinel_password: String::new(),
            options: Default::default(),
            organization: Default::default(),
            id: "conn-1".into(),
            name: "redis".into(),
            database: String::new(),
            host: "localhost".into(),
            port: 6379,
            user: "default".into(),
            password: String::new(),
            role: "read/write".into(),
            environment: crate::Environment::default(),
            safe_mode: crate::SafeMode::default(),
            last_activity_at: None,
            db_number: 0,
            use_tls: false,
            verify_tls_cert: true,
            read_only: false,
            ssh_tunnel: crate::SshTunnelConfig::default(),
        });

        upsert(&context, CredentialStorageMode::PlainSqlite, &connection)
            .await
            .expect("clear credential");
        let roundtrip = read_all(&context, CredentialStorageMode::PlainSqlite)
            .await
            .expect("read_all");
        assert!(!roundtrip.contains_key("conn-1"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn bastion_secret_namespace_does_not_collide_with_database_password() {
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["bastion-1"]).await;
        write_all(
            &context,
            CredentialStorageMode::PlainSqlite,
            &creds(&[("bastion-1", "database-secret")]),
        )
        .await
        .expect("seed database credential");

        let original = read_all(&context, CredentialStorageMode::PlainSqlite)
            .await
            .expect("read original");
        let patched = apply_bastion_secret_patch(
            original,
            &BastionSecretPatch {
                bastion_id: "bastion-1".to_string(),
                auth_method: BastionAuthMethod::Password,
                password: SecretChange::Set {
                    value: "ssh-secret".to_string(),
                },
                private_key_content: SecretChange::Keep,
                passphrase: SecretChange::Keep,
            },
        );
        write_all(&context, CredentialStorageMode::PlainSqlite, &patched)
            .await
            .expect("write bastion secret");

        let roundtrip = read_all(&context, CredentialStorageMode::PlainSqlite)
            .await
            .expect("read_all");
        assert_eq!(
            roundtrip.get("bastion-1"),
            Some(&"database-secret".to_string())
        );
        assert_eq!(
            roundtrip.get(&bastion_secret_id("bastion-1", "password")),
            Some(&"ssh-secret".to_string())
        );
        assert_eq!(
            read_bastion_secret(
                &context,
                CredentialStorageMode::PlainSqlite,
                "bastion-1",
                "password"
            )
            .await
            .expect("read bastion secret")
            .as_deref(),
            Some("ssh-secret")
        );
    }

    fn postgres_fixture(port: u16) -> StoredConnection {
        serde_json::from_value(serde_json::json!({
            "engine": "PostgreSQL",
            "id": "connection-1",
            "name": "Postgres",
            "database": "app",
            "host": "db.internal",
            "port": port,
            "user": "app",
            "password": "",
            "role": "read/write",
            "ssl": true,
            "tlsOptions": { "mode": "verify-full" }
        }))
        .expect("postgres fixture")
    }

    fn postgres_mut(connection: &mut StoredConnection) -> &mut crate::PgStoredConnection {
        let StoredConnection::PostgreSQL(pg) = connection else {
            panic!("expected PostgreSQL fixture");
        };
        pg
    }

    #[test]
    fn hydration_is_bound_to_endpoint_identity_and_transport() {
        let stored = postgres_fixture(5432);
        let mut supplied = stored.clone();
        assert!(destination_matches(&supplied, &stored));

        postgres_mut(&mut supplied).database = "another_database".into();
        assert!(destination_matches(&supplied, &stored));
        postgres_mut(&mut supplied).host = "attacker.example".into();
        assert!(!destination_matches(&supplied, &stored));
        postgres_mut(&mut supplied).host = "db.internal".into();
        postgres_mut(&mut supplied)
            .tls_options
            .as_mut()
            .unwrap()
            .mode = crate::PgTlsMode::Disable;
        assert!(!destination_matches(&supplied, &stored));
    }

    #[test]
    fn hydration_treats_default_and_explicit_postgres_ports_as_the_same_destination() {
        let stored = postgres_fixture(0);
        let mut supplied = stored.clone();
        postgres_mut(&mut supplied).port = 5432;
        assert!(destination_matches(&supplied, &stored));
    }

    #[test]
    fn bastion_secret_patch_prunes_inactive_auth_and_clears_passphrase() {
        let password_key = bastion_secret_id("bastion-1", "password");
        let key_content_key = bastion_secret_id("bastion-1", "privateKeyContent");
        let passphrase_key = bastion_secret_id("bastion-1", "passphrase");
        let original = creds(&[
            ("conn-1", "database-secret"),
            (&password_key, "ssh-password"),
            (&key_content_key, "old-key"),
            (&passphrase_key, "old-phrase"),
        ]);

        let patched = apply_bastion_secret_patch(
            original,
            &BastionSecretPatch {
                bastion_id: "bastion-1".to_string(),
                auth_method: BastionAuthMethod::PrivateKeyContent,
                password: SecretChange::Keep,
                private_key_content: SecretChange::Set {
                    value: "new-key".to_string(),
                },
                passphrase: SecretChange::Clear,
            },
        );

        assert_eq!(patched.get("conn-1"), Some(&"database-secret".to_string()));
        assert!(!patched.contains_key(&password_key));
        assert_eq!(patched.get(&key_content_key), Some(&"new-key".to_string()));
        assert!(!patched.contains_key(&passphrase_key));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn write_all_to_plain_preserves_rows_after_topology_cleanup() {
        // Regression: with three backends naively iterating ALL_MODES
        // and calling clear(), Encrypted.clear() would wipe the row
        // PlainSqliteBackend just wrote. `clear_inactive_storage` is
        // the topology-aware helper that prevents this — confirm it
        // does.
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["conn-1", "conn-2"]).await;
        let entries = creds(&[("conn-1", "alpha"), ("conn-2", "beta")]);
        write_all(&context, CredentialStorageMode::PlainSqlite, &entries)
            .await
            .expect("write_all");
        let roundtrip = read_all(&context, CredentialStorageMode::PlainSqlite)
            .await
            .expect("read_all");
        assert_eq!(roundtrip, entries);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn change_mode_plain_to_encrypted_preserves_credentials() {
        // The headline mode-switch invariant: every credential
        // survives the move. Run a full Plain → Encrypted migration
        // and assert the new backend reports the same map.
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["a", "b", "c"]).await;
        let entries = creds(&[("a", "alpha"), ("b", "beta"), ("c", "gamma")]);
        write_all(&context, CredentialStorageMode::PlainSqlite, &entries)
            .await
            .expect("seed plain");
        change_mode(
            &context,
            CredentialStorageMode::PlainSqlite,
            CredentialStorageMode::EncryptedSqlite,
            Some("a different passphrase"),
        )
        .await
        .expect("change_mode");
        let migrated = read_all(&context, CredentialStorageMode::EncryptedSqlite)
            .await
            .expect("read encrypted");
        assert_eq!(migrated, entries);
        clear_session_key(&context);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn change_mode_encrypted_to_plain_preserves_credentials() {
        // The reverse direction. Migrating away from encrypted also
        // clears the session key (setup_mode for non-encrypted modes
        // unsets it), so we verify final state via a fresh PlainSqlite
        // backend without a session key.
        let (_dir, pool, context) = fixture().await;
        clear_session_key(&context);
        seed_connections(&pool, &["a", "b"]).await;
        let key = create_verifier(&pool, "passphrase")
            .await
            .expect("verifier");
        set_session_key(&context, key);
        let entries = creds(&[("a", "alpha"), ("b", "beta")]);
        write_all(&context, CredentialStorageMode::EncryptedSqlite, &entries)
            .await
            .expect("seed encrypted");
        change_mode(
            &context,
            CredentialStorageMode::EncryptedSqlite,
            CredentialStorageMode::PlainSqlite,
            None,
        )
        .await
        .expect("change_mode");
        assert!(
            !is_unlocked(&context),
            "session key cleared after move to plain"
        );
        let migrated = read_all(&context, CredentialStorageMode::PlainSqlite)
            .await
            .expect("read plain");
        assert_eq!(migrated, entries);
    }
}

#[cfg(test)]
mod context_tests;

#[cfg(feature = "isolated-profile")]
pub(crate) use native::{recover as recover_native, recovery_required as native_recovery_required};
