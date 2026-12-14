//! Native forms share one editing model, secure AX fields and deterministic
//! keyboard return. Stored passwords are never loaded into an editor.
use crate::{
    accessible_editor::{AccessibleEditor, fresh_editor},
    controller::Host,
};
use dbunk_lib::backend::*;
use editor::Editor;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PathPromptOptions,
    Role, SharedString, Task, Window,
    accesskit::{Action, Live, Toggled},
    div,
    prelude::*,
    px,
};
use std::{collections::HashMap, sync::Arc};

mod bastions;
pub(crate) mod create_table;
mod diagnosis;
mod engine;
mod engine_view;
mod navigation;
pub(crate) mod project_scan;
mod render;
mod tunnel;
mod uri;
mod validation;
#[cfg(feature = "headless-verification")]
pub(crate) mod verify;

type FormJob =
    futures_util::future::BoxFuture<'static, (Option<String>, Result<Option<String>, String>)>;

pub enum FormEvent {
    Saved,
    Cancelled,
    Renamed(String),
    OpenTable {
        schema: String,
        table: String,
    },
    ConfirmedDiscard,
    /// Leave the new-connection form for the project folder scan.
    ScanProject,
}
#[derive(Clone, Copy)]
enum FormAction {
    Submit,
    ImportUri,
    ScanProject,
    ImportService,
    Test,
    Cancel,
    Reset,
    ConfirmReset,
    Recover,
    Discard,
    Delete,
    Mode(DevelopmentStorageMode),
    Environment(DevelopmentEnvironment),
    Safe(DevelopmentSafeMode),
    Tls(DevelopmentTlsMode),
    MySqlTls(MySqlTlsMode),
    ReadOnly,
    Favorite,
    Pick(&'static str),
    Bastion(bastions::Action),
    Tunnel,
    TunnelVia(usize),
    Engine(engine::Engine),
    EngineToggle(engine::Toggle),
    Acknowledge,
    /// Read credential settings again after the user grants Keychain access.
    RetryKeychain,
}
/// How a form message reads: errors shake and take the danger colour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tone {
    Info,
    Success,
    Error,
}
enum Kind {
    Credentials(DevelopmentSettings),
    Connection { id: Option<String> },
    Rename,
    OpenTable,
    Delete(String),
    Discard,
    ResetWorkspace,
    Bastions(Box<bastions::State>),
}
struct Field {
    key: &'static str,
    label: &'static str,
    editor: Entity<Editor>,
    accessible: Entity<AccessibleEditor>,
}
pub struct Form {
    host: Arc<Host>,
    kind: Kind,
    fields: Vec<Field>,
    controls: HashMap<String, FocusHandle>,
    navigation: navigation::Navigation,
    mode: DevelopmentStorageMode,
    environment: DevelopmentEnvironment,
    safe: DevelopmentSafeMode,
    tls: DevelopmentTlsMode,
    read_only: bool,
    favorite: bool,
    busy: bool,
    confirm_reset: bool,
    message: Option<String>,
    tone: Tone,
    /// Bumped by every new message so a repeated error still shakes.
    message_seq: u64,
    /// Body text of a confirmation page (delete, discard, reset).
    prompt: Option<String>,
    acknowledged: bool,
    /// Inline field errors show after the first submit or test.
    attempted: bool,
    task: Option<Task<()>>,
    diagnosis: Option<diagnosis::State>,
    tunnel: Option<tunnel::State>,
    engine: engine::Engine,
    toggles: engine::Toggles,
    saved_aad_token: bool,
    saved_passwordless_sql: bool,
    /// The field whose editor has focus at the last render; its well shows
    /// the accent edge.
    focused_field: Option<&'static str>,
    /// The name the last provider import filled in, so a later import can
    /// replace it while a name the user typed is kept.
    imported_name: Option<String>,
}
impl EventEmitter<FormEvent> for Form {}
impl Form {
    fn base(host: Arc<Host>, kind: Kind, cx: &Context<Self>) -> Self {
        Self {
            host,
            kind,
            fields: Vec::new(),
            controls: HashMap::from([
                ("Cancel".into(), cx.focus_handle()),
                ("Submit".into(), cx.focus_handle()),
                ("Recover credentials".into(), cx.focus_handle()),
            ]),
            navigation: navigation::Navigation::default(),
            mode: DevelopmentStorageMode::PlainSqlite,
            environment: DevelopmentEnvironment::Development,
            safe: DevelopmentSafeMode::Protected,
            tls: DevelopmentTlsMode::Disable,
            read_only: false,
            favorite: false,
            busy: false,
            confirm_reset: false,
            message: None,
            tone: Tone::Info,
            message_seq: 0,
            prompt: None,
            acknowledged: false,
            attempted: false,
            task: None,
            diagnosis: None,
            tunnel: None,
            engine: engine::Engine::Postgres,
            toggles: engine::Toggles::default(),
            saved_aad_token: false,
            saved_passwordless_sql: false,
            focused_field: None,
            imported_name: None,
        }
    }
    fn say(&mut self, text: impl Into<String>, tone: Tone) {
        self.message = Some(text.into());
        self.tone = tone;
        self.message_seq = self.message_seq.wrapping_add(1);
    }
    fn fail(&mut self, text: impl Into<String>) {
        self.say(text, Tone::Error);
    }
    fn note(&mut self, text: impl Into<String>) {
        self.say(text, Tone::Info);
    }
    fn field(
        &mut self,
        key: &'static str,
        label: &'static str,
        value: String,
        secret: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.field_editor(value, secret, window, cx);
        let accessible = cx.new(|cx| AccessibleEditor::field(editor.clone(), label, secret, cx));
        self.fields.push(Field {
            key,
            label,
            editor,
            accessible,
        });
    }
    /// Initial and URI-imported fields share construction, so every editor
    /// invalidates a stale diagnosis when edited.
    fn field_editor(
        &mut self,
        value: String,
        secret: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<Editor> {
        let editor = cx.new(|cx| {
            let mut editor = fresh_editor(value, editor::EditorMode::SingleLine, window, cx);
            editor.set_masked(secret, cx);
            editor
        });
        cx.subscribe(&editor, |this, _, event, cx| {
            if !matches!(event, editor::EditorEvent::BufferEdited) {
                return;
            }
            if let Some(state) = &mut this.diagnosis {
                state.invalidate();
                this.message = None;
            }
            // Inline errors follow the text once they are showing.
            if this.attempted || this.diagnosis.is_some() {
                cx.notify();
            }
        })
        .detach();
        editor
    }
    pub fn credentials(
        host: Arc<Host>,
        settings: DevelopmentSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Encrypted SQLite is the recommended first choice, as before.
        let mode = settings
            .mode
            .unwrap_or(DevelopmentStorageMode::EncryptedSqlite);
        let state = settings.state;
        let mut form = Self::base(host, Kind::Credentials(settings), cx);
        form.mode = mode;
        if state != DevelopmentCredentialState::NeedsRecovery {
            form.field(
                "password",
                if state == DevelopmentCredentialState::NeedsUnlock {
                    "Credential password"
                } else {
                    "New credential password"
                },
                String::new(),
                true,
                window,
                cx,
            );
        }
        if matches!(
            state,
            DevelopmentCredentialState::NeedsOnboarding | DevelopmentCredentialState::Ready
        ) {
            form.field(
                "confirm",
                "Confirm password",
                String::new(),
                true,
                window,
                cx,
            );
        }
        form.focus(window, cx);
        form
    }
    pub fn connection(
        host: Arc<Host>,
        connection: Option<DevelopmentConnection>,
        retained: std::rc::Rc<std::cell::Cell<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let data = connection
            .as_ref()
            .and_then(|connection| connection.postgres.clone())
            .unwrap_or_else(|| connection_defaults(host.backend.native_profile_kind()));
        // Plan 031: non-PostgreSQL records edit through their own field set.
        let settings = connection
            .as_ref()
            .and_then(|connection| connection.settings.clone())
            .filter(|settings| engine::Engine::of(settings) != engine::Engine::Postgres);
        let mut form = Self::base(
            host,
            Kind::Connection {
                id: connection.as_ref().map(|connection| connection.id.clone()),
            },
            cx,
        );
        form.diagnosis = Some(diagnosis::State::new(retained));
        if form.host.backend.native_profile_kind() == Some(NativeProfileKind::GeneralPostgres) {
            form.tunnel = Some(tunnel::State::new(match &settings {
                Some(settings) => engine::stored_tunnel(settings),
                None => data.ssh_tunnel.clone(),
            }));
        }
        form.environment = data.environment;
        form.safe = data.safe_mode;
        form.tls = data.tls.mode;
        form.toggles.pg_ticket = data.driver_options.kerberos_service.is_some();
        form.toggles.pg_gss_encryption = data.driver_options.gss_encryption;
        form.toggles.pg_passfile = data.driver_options.passfile.is_some();
        form.read_only = data.read_only;
        let mut engine_values = Vec::new();
        if let Some(settings) = &settings {
            let policy = engine::Policy::of(settings);
            form.engine = engine::Engine::of(settings);
            form.toggles = engine::Toggles::from_settings(settings);
            if form.engine == engine::Engine::SqlServer {
                form.saved_aad_token = form.toggles.aad_token;
                form.saved_passwordless_sql = form.toggles.passwordless_sql();
            }
            form.environment = policy.environment;
            form.safe = policy.safe_mode;
            form.read_only = policy.read_only;
            engine_values = engine::initial_values(settings);
        }
        form.favorite = connection
            .as_ref()
            .is_some_and(|connection| connection.organization.is_favorite);
        for (key, label, value) in [
            ("name", "Name", data.name),
            ("path", "Database file", String::new()),
            ("host", "Host", data.host),
            ("port", "Port", data.port.to_string()),
            (
                "pg-hosts",
                "Alternate hosts",
                data.driver_options.alternate_hosts.unwrap_or_default(),
            ),
            (
                "channel-binding",
                "Channel binding",
                data.driver_options.channel_binding.unwrap_or_default(),
            ),
            (
                "pg-negotiation",
                "TLS negotiation (postgres / direct)",
                data.driver_options.ssl_negotiation.unwrap_or_default(),
            ),
            (
                "pg-min-protocol",
                "Minimum TLS (TLSv1.2 / TLSv1.3)",
                data.driver_options
                    .ssl_min_protocol_version
                    .unwrap_or_default(),
            ),
            (
                "pg-max-protocol",
                "Maximum TLS (TLSv1.2 / TLSv1.3)",
                data.driver_options
                    .ssl_max_protocol_version
                    .unwrap_or_default(),
            ),
            ("pg-service", "Service name", String::new()),
            (
                "pg-passfile",
                "Password file",
                data.driver_options.passfile.unwrap_or_default(),
            ),
            (
                "pg-kerberos",
                "Kerberos service",
                data.driver_options
                    .kerberos_service
                    .unwrap_or_else(|| "postgres".into()),
            ),
            ("cql-bundle", "Secure connect bundle (.zip)", String::new()),
            ("peers", "Peer mapping (IP=IP:port@TLS name)", String::new()),
            ("rack", "Local rack", String::new()),
            ("cql-page-size", "Page size (1 to 5000)", String::new()),
            ("cql-keepalive", "Keepalive (seconds)", String::new()),
            ("cql-pool", "Connections per host (1 to 16)", String::new()),
            ("cql-connect", "Connect timeout (ms)", String::new()),
            ("cql-request", "Request timeout (ms)", String::new()),
            (
                "cql-agreement",
                "Schema agreement timeout (ms)",
                String::new(),
            ),
            (
                "cql-metadata",
                "Schema metadata (none, basic, full)",
                String::new(),
            ),
            ("cql-routing", "Routing (local, failover)", String::new()),
            (
                "cql-read-policy",
                "Read policy (none, retry, speculative)",
                String::new(),
            ),
            (
                "pg-target",
                "Target session (e.g. read-write)",
                data.driver_options.target_session_attrs.unwrap_or_default(),
            ),
            (
                "pg-balance",
                "Host order (disable or random)",
                data.driver_options.load_balance_hosts.unwrap_or_default(),
            ),
            ("mysql-mode", "SQL mode (comma separated)", String::new()),
            ("redis-connect", "Connect timeout (ms)", String::new()),
            ("redis-command", "Command timeout (ms)", String::new()),
            ("redis-client", "Client name", String::new()),
            ("ch-connect", "Connect timeout (ms)", String::new()),
            ("ch-query", "Query timeout (ms)", String::new()),
            ("ch-browse", "Browse timeout (ms)", String::new()),
            (
                "ch-compression",
                "Compression (none, gzip, lz4, zstd)",
                String::new(),
            ),
            (
                "ch-aggregates",
                "Aggregate output (state, final, hex)",
                String::new(),
            ),
            ("sql-connect", "Login timeout (ms)", String::new()),
            ("sql-query", "Query timeout (ms)", String::new()),
            ("sql-packet", "Packet size (bytes)", String::new()),
            ("sql-workstation", "Workstation ID", String::new()),
            ("mysql-connect", "Connect timeout (ms)", String::new()),
            ("mysql-statement", "Statement timeout (ms)", String::new()),
            ("mysql-idle", "Idle timeout (seconds)", String::new()),
            ("mysql-read", "Server read timeout (seconds)", String::new()),
            (
                "mysql-write",
                "Server write timeout (seconds)",
                String::new(),
            ),
            (
                "mysql-lock-wait",
                "InnoDB lock wait (seconds)",
                String::new(),
            ),
            (
                "transaction-isolation",
                "Transaction isolation",
                String::new(),
            ),
            (
                "sql-keystore",
                "Java keystore (.jks, .p12 or .pfx)",
                String::new(),
            ),
            ("sql-key-alias", "Trusted key alias", String::new()),
            (
                "sql-vault-key",
                "Azure Key Vault key URL with version",
                String::new(),
            ),
            ("sql-vault-tenant", "Azure tenant ID", String::new()),
            (
                "sql-vault-identity",
                "Vault VM identity (system or client ID)",
                String::new(),
            ),
            (
                "sql-enclave-hgs",
                "Enclave attestation URL (HGS)",
                String::new(),
            ),
            ("sql-key-password", "Keystore password", String::new()),
            ("sql-app", "Application name", String::new()),
            ("sql-language", "Language", String::new()),
            ("sql-date-format", "Date order (e.g. ymd)", String::new()),
            ("sql-lock-timeout", "Lock timeout (ms)", String::new()),
            ("mysql-hosts", "Alternate hosts", String::new()),
            (
                "mysql-target",
                "Target (any, read-write, read-only)",
                String::new(),
            ),
            ("ch-settings", "Settings (name=value)", String::new()),
            ("sentinel-user", "Sentinel user", String::new()),
            ("sentinel-password", "Sentinel password", String::new()),
            (
                "cipher-compatibility",
                "SQLCipher version (1 to 4)",
                String::new(),
            ),
            ("cipher-page", "Cipher page size (bytes)", String::new()),
            ("cipher-header", "Plaintext header (bytes)", String::new()),
            (
                "cipher-salt",
                "External salt (32 hex digits)",
                String::new(),
            ),
            ("cipher-use-hmac", "Page HMAC (on / off)", String::new()),
            ("cipher-iter", "KDF iterations", String::new()),
            (
                "cipher-kdf",
                "KDF hash (SHA1, SHA256, SHA512)",
                String::new(),
            ),
            (
                "cipher-hmac",
                "HMAC hash (SHA1, SHA256, SHA512)",
                String::new(),
            ),
            ("copy-source", "Copy from file (optional)", String::new()),
            ("copy-key", "Source key (if encrypted)", String::new()),
            ("copy-cipher", "Source cipher options (JSON)", String::new()),
            ("attachments", "Attachments (JSON)", String::new()),
            (
                "sqlite-extensions",
                "Trusted extensions (JSON)",
                String::new(),
            ),
            ("attachment-keys", "Attachment keys (JSON)", String::new()),
            ("db-number", "Database number", "0".into()),
            ("mysql-socket", "Unix socket", String::new()),
            (
                "mysql-server-key",
                "Server RSA public key (PEM)",
                String::new(),
            ),
            ("mysql-charset", "Character set", String::new()),
            ("mysql-collation", "Collation", String::new()),
            ("mysql-time-zone", "Time zone", String::new()),
            ("sqlite-cache", "Cache size (KiB)", String::new()),
            ("sqlite-mmap", "Memory map (bytes)", String::new()),
            ("sqlite-pragmas", "Pragmas (name=value, …)", String::new()),
            ("ch-threads", "Max threads", String::new()),
            ("ch-time", "Max execution time (s)", String::new()),
            ("ch-memory", "Max memory (bytes)", String::new()),
            ("redis-sentinel", "Sentinel service", String::new()),
            (
                "redis-peers",
                "Cluster or Sentinel address map",
                String::new(),
            ),
            ("database", "Database", data.database),
            ("local-dc", "Local datacenter", String::new()),
            ("url-path", "URL path", String::new()),
            ("user", "User", data.user),
            ("password", "Database password", String::new()),
            (
                "project",
                "Project",
                connection
                    .as_ref()
                    .map(|c| c.organization.project.clone())
                    .unwrap_or_default(),
            ),
            (
                "folder",
                "Folder",
                connection
                    .as_ref()
                    .map(|c| c.organization.folder.clone())
                    .unwrap_or_default(),
            ),
            (
                "color",
                "Color",
                connection
                    .as_ref()
                    .map(|c| c.organization.color.clone())
                    .unwrap_or_default(),
            ),
            (
                "root-cert",
                "Root certificate",
                data.tls.root_cert_path.unwrap_or_default(),
            ),
            (
                "client-cert",
                "Client certificate",
                data.tls.client_cert_path.unwrap_or_default(),
            ),
            (
                "client-key",
                "Client key",
                data.tls.client_key_path.unwrap_or_default(),
            ),
            (
                "server-name",
                "TLS server name",
                data.tls.server_name.unwrap_or_default(),
            ),
            ("tls-min-version", "Minimum TLS (1.2 or 1.3)", String::new()),
            ("tls-max-version", "Maximum TLS (1.2 or 1.3)", String::new()),
            (
                "busy-timeout",
                "Busy timeout (ms, default 5000)",
                String::new(),
            ),
            (
                "consistency",
                "Consistency (default LOCAL_QUORUM)",
                String::new(),
            ),
            (
                "serial-consistency",
                "Serial consistency (default LOCAL_SERIAL)",
                String::new(),
            ),
            (
                "compression",
                "Compression (none, LZ4 or Snappy)",
                String::new(),
            ),
            (
                "application-name",
                "Application name",
                data.driver_options.application_name.unwrap_or_default(),
            ),
            (
                "time-zone",
                "Time zone",
                data.driver_options.time_zone.unwrap_or_default(),
            ),
            (
                "lock-timeout",
                "Lock timeout (ms)",
                number(data.driver_options.lock_timeout_ms),
            ),
            (
                "statement-timeout",
                "Statement timeout (ms)",
                number(data.driver_options.statement_timeout_ms),
            ),
            (
                "idle-timeout",
                "Idle transaction timeout (ms)",
                number(data.driver_options.idle_in_transaction_timeout_ms),
            ),
            (
                "connect-timeout",
                "Connect timeout (ms)",
                number(data.driver_options.connect_timeout_ms),
            ),
            (
                "pg-keepalives",
                "TCP keepalives (1 or 0)",
                number(data.driver_options.keepalives.map(u32::from)),
            ),
            (
                "pg-keepalive-interval",
                "Keepalive interval (seconds)",
                number(data.driver_options.keepalive_interval_seconds),
            ),
            (
                "pg-keepalive-count",
                "Keepalive probes",
                number(data.driver_options.keepalive_count),
            ),
            (
                "keepalive",
                "Keepalive idle (seconds)",
                number(data.driver_options.keepalive_seconds),
            ),
            (
                "search-path",
                "Search path (comma separated)",
                data.driver_options
                    .default_search_path
                    .unwrap_or_default()
                    .join(", "),
            ),
            (
                "role",
                "Default role",
                data.driver_options.default_role.unwrap_or_default(),
            ),
        ] {
            if !form.engine_selectable() && !form.engine.shows(key) {
                continue;
            }
            let value = engine_values
                .iter()
                .find(|(engine_key, _)| *engine_key == key)
                .map_or(value, |(_, engine_value)| engine_value.clone());
            form.field(
                key,
                label,
                value,
                matches!(
                    key,
                    "password"
                        | "sentinel-password"
                        | "sql-key-password"
                        | "attachment-keys"
                        | "copy-key"
                ),
                window,
                cx,
            );
        }
        form.update_engine_labels(cx);
        if let Some(initial) = form
            .tunnel
            .as_ref()
            .map(|tunnel| tunnel::FIELDS.map(|(key, label)| (key, label, tunnel.initial(key))))
        {
            for (key, label, value) in initial {
                form.field(key, label, value, false, window, cx);
            }
            form.load_tunnel_choices(window, cx);
        }
        form.focus(window, cx);
        form
    }
    pub fn rename(
        host: Arc<Host>,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = Self::base(host, Kind::Rename, cx);
        form.field("name", "Query name", name, false, window, cx);
        form.focus(window, cx);
        form
    }
    pub fn open_table(host: Arc<Host>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut form = Self::base(host, Kind::OpenTable, cx);
        form.field("schema", "Schema", "public".into(), false, window, cx);
        form.field("table", "Table", String::new(), false, window, cx);
        form.focus(window, cx);
        form
    }
    pub fn delete_connection(
        host: Arc<Host>,
        connection: DevelopmentConnection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = Self::base(host, Kind::Delete(connection.id), cx);
        form.prompt = Some(format!(
            "Delete {}? Saved query drafts will be kept, disconnected.",
            connection.name
        ));
        form.focus(window, cx);
        form
    }
    pub fn discard_drafts(host: Arc<Host>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut form = Self::base(host, Kind::Discard, cx);
        form.prompt =
            Some("Discard unsaved drafts and close? The last saved workspace will be kept.".into());
        form.focus(window, cx);
        form
    }
    pub fn reset_workspace(host: Arc<Host>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut form = Self::base(host, Kind::ResetWorkspace, cx);
        form.prompt = Some("Reset saved query drafts? Connections are kept and the workspace stays open. Export the saved JSON first if you need to preserve it.".into());
        form.focus(window, cx);
        form
    }
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(field) = self
            .fields
            .iter()
            .find(|field| self.field_visible(field.key))
        {
            window.focus(&field.editor.focus_handle(cx), cx);
        } else {
            // Gates have no Cancel; land on the action that moves them on.
            let key = match &self.kind {
                Kind::Credentials(settings)
                    if settings.state == DevelopmentCredentialState::NeedsRecovery =>
                {
                    "Recover credentials"
                }
                _ if !self.dismissible() => "Submit",
                _ => "Cancel",
            };
            if let Some(handle) = self.controls.get(key) {
                window.focus(handle, cx);
            }
        }
    }
    fn value(&self, key: &str, cx: &App) -> String {
        self.fields
            .iter()
            .find(|field| field.key == key)
            .map(|field| field.editor.read(cx).text(cx))
            .unwrap_or_default()
    }
    fn secondary_password(&self, cx: &App) -> String {
        match self.engine {
            engine::Engine::Sqlite => self.value("attachment-keys", cx),
            engine::Engine::SqlServer if self.toggles.always_encrypted => {
                self.value("sql-key-password", cx)
            }
            engine::Engine::Redis if self.shows_field("sentinel-password") => {
                self.value("sentinel-password", cx)
            }
            _ => String::new(),
        }
    }
    fn connection_input(&self, cx: &App) -> Result<DevelopmentPostgresConnection, String> {
        let optional = |key| {
            if self.toggles.pg_ticket && !self.toggles.shows(self.engine, key) {
                return None;
            }
            let value = self.value(key, cx);
            if value.trim().is_empty() {
                None
            } else {
                Some(value.trim().to_owned())
            }
        };
        let numeric = |key| -> Result<Option<u32>, String> {
            optional(key)
                .map(|value| {
                    value
                        .parse()
                        .map_err(|_| format!("Invalid numeric value for {key}"))
                })
                .transpose()
        };
        let port = self
            .value("port", cx)
            .parse::<u16>()
            .map_err(|_| "Port must be between 1 and 65535")?;
        if port == 0 {
            return Err("Port must be between 1 and 65535".into());
        }
        Ok(DevelopmentPostgresConnection {
            name: self.value("name", cx),
            host: self.value("host", cx),
            port,
            database: self.value("database", cx),
            user: self.value("user", cx),
            environment: self.environment,
            safe_mode: self.safe,
            read_only: self.read_only,
            tls: DevelopmentTlsOptions {
                mode: self.tls,
                root_cert_path: optional("root-cert"),
                client_cert_path: optional("client-cert"),
                client_key_path: optional("client-key"),
                server_name: optional("server-name"),
            },
            driver_options: DevelopmentDriverOptions {
                statement_timeout_ms: numeric("statement-timeout")?,
                alternate_hosts: optional("pg-hosts"),
                channel_binding: optional("channel-binding"),
                ssl_negotiation: optional("pg-negotiation"),
                ssl_min_protocol_version: optional("pg-min-protocol"),
                ssl_max_protocol_version: optional("pg-max-protocol"),
                passfile: match (self.toggles.pg_passfile, optional("pg-passfile")) {
                    (true, Some(path)) => Some(path),
                    (true, None) => return Err("Choose a PostgreSQL password file".into()),
                    (false, Some(_)) => return Err(
                        "Review the password file path, then select Use password file or clear the path".into(),
                    ),
                    (false, None) => None,
                },
                gss_encryption: self.toggles.pg_gss_encryption,
                kerberos_service: if self.toggles.pg_ticket {
                    Some(optional("pg-kerberos").ok_or("Enter the Kerberos service name")?)
                } else {
                    None
                },
                target_session_attrs: optional("pg-target"),
                load_balance_hosts: optional("pg-balance"),
                application_name: optional("application-name"),
                time_zone: optional("time-zone"),
                lock_timeout_ms: numeric("lock-timeout")?,
                idle_in_transaction_timeout_ms: numeric("idle-timeout")?,
                connect_timeout_ms: numeric("connect-timeout")?,
                keepalive_seconds: numeric("keepalive")?,
                keepalives: match numeric("pg-keepalives")? {
                    Some(0) => Some(false),
                    Some(1) => Some(true),
                    None => None,
                    _ => return Err("Use 1 or 0 for TCP keepalives".into()),
                },
                keepalive_interval_seconds: numeric("pg-keepalive-interval")?,
                keepalive_count: numeric("pg-keepalive-count")?,
                default_search_path: optional("search-path").map(|value| {
                    value
                        .split(',')
                        .map(|part| part.trim().to_owned())
                        .collect()
                }),
                default_role: optional("role"),
            },
            ssh_tunnel: self.tunnel_input(cx)?,
        })
    }
    /// The selected engine's record; PostgreSQL keeps its dedicated input.
    fn engine_input(&self, cx: &App) -> Result<DevelopmentEngineConnection, String> {
        if self.engine == engine::Engine::Postgres {
            return self
                .connection_input(cx)
                .map(DevelopmentEngineConnection::PostgreSQL);
        }
        let ssh_tunnel = if self.engine.tunnels() {
            self.tunnel_input(cx)?
        } else {
            None
        };
        engine::input(
            self.engine,
            |key| self.value(key, cx),
            engine::Policy {
                environment: self.environment,
                safe_mode: self.safe,
                read_only: self.read_only,
            },
            self.toggles,
            ssh_tunnel,
        )
    }
    /// Only a new connection in a general profile may change engine.
    fn engine_selectable(&self) -> bool {
        matches!(self.kind, Kind::Connection { id: None })
            && self.host.backend.native_profile_kind() == Some(NativeProfileKind::GeneralPostgres)
    }
    fn select_engine(&mut self, to: engine::Engine, window: &mut Window, cx: &mut Context<Self>) {
        if !self.engine_selectable() || to == self.engine {
            return;
        }
        if self.engine == engine::Engine::SqlServer && self.toggles.managed_identity {
            // A client ID is not a login for another database.
            self.toggles.managed_identity = false;
            self.replace_field("user", String::new(), window, cx);
        }
        let changes =
            engine::switch_defaults(self.engine, to, self.toggles, |key| self.value(key, cx));
        for (key, value) in changes {
            if let Some(field) = self.fields.iter().find(|field| field.key == key) {
                field
                    .editor
                    .update(cx, |editor, cx| editor.set_text(value, window, cx));
            }
        }
        if self.toggles.pg_gss_encryption {
            self.tls = DevelopmentTlsMode::VerifyFull;
        }
        self.toggles.pg_ticket = false;
        self.toggles.pg_gss_encryption = false;
        self.toggles.pg_passfile = false;
        self.toggles.cql_bundle = false;
        self.toggles.always_encrypted = false;
        self.engine = to;
        // Never send an imported credential or client identity to another
        // engine. Fresh editors also keep secrets out of the new undo stack.
        for key in [
            "password",
            "pg-passfile",
            "cql-bundle",
            "sql-keystore",
            "sql-key-alias",
            "sql-vault-key",
            "sql-vault-tenant",
            "sql-vault-identity",
            "sql-enclave-hgs",
            "sql-key-password",
            "attachment-keys",
            "sqlite-extensions",
            "copy-source",
            "copy-cipher",
            "copy-key",
            "sentinel-password",
            "root-cert",
            "client-cert",
            "client-key",
            "server-name",
            "tls-min-version",
            "tls-max-version",
            "mysql-server-key",
        ] {
            if key == "password" || !self.value(key, cx).is_empty() {
                self.replace_field(key, String::new(), window, cx);
            }
        }
        self.update_engine_labels(cx);
    }

    fn update_engine_labels(&mut self, cx: &mut Context<Self>) {
        let cassandra = self.engine == engine::Engine::Cassandra;
        let token = self.engine == engine::Engine::SqlServer && self.toggles.aad_token;
        let managed = self.engine == engine::Engine::SqlServer && self.toggles.managed_identity;
        for field in &mut self.fields {
            let label = match field.key {
                "user" if managed => "Managed identity client ID (optional)",
                "user" => "User",
                "host" if self.engine == engine::Engine::Redis => "Host or Unix socket",
                "host" if cassandra => "Contact points (comma separated)",
                "host" => "Host",
                "database" if cassandra => "Keyspace",
                "database" => "Database",
                "password"
                    if self.engine == engine::Engine::Sqlite && self.toggles.cipher_raw_key =>
                {
                    "Key (64 hex digits, plus optional 32 for salt)"
                }
                "password" if self.engine == engine::Engine::Sqlite => "SQLCipher passphrase",
                "password"
                    if self.engine == engine::Engine::Cassandra && self.toggles.cql_bundle =>
                {
                    "Database token"
                }
                "password" if token => "Microsoft Entra access token",
                "password" => "Database password",
                _ => continue,
            };
            if field.label != label {
                field.label = label;
                field.accessible = cx.new(|cx| {
                    AccessibleEditor::field(
                        field.editor.clone(),
                        label,
                        field.key == "password",
                        cx,
                    )
                });
            }
        }
    }

    fn needs_fresh_sql_secret(&self) -> bool {
        self.engine == engine::Engine::SqlServer
            && !self.toggles.passwordless_sql()
            && (self.saved_passwordless_sql || self.saved_aad_token != self.toggles.aad_token)
    }

    /// The credential gate cannot be dismissed until storage is ready: the
    /// workspace behind it has no usable credentials.
    fn dismissible(&self) -> bool {
        match &self.kind {
            Kind::Credentials(settings) => settings.state == DevelopmentCredentialState::Ready,
            _ => true,
        }
    }
    /// Inline errors for the visible fields of this form.
    fn field_errors(&self, cx: &App) -> validation::Errors {
        match &self.kind {
            Kind::Connection { .. } => {
                let mut errors = validation::connection(self.engine, |key| self.value(key, cx));
                if self.engine == engine::Engine::Cassandra && self.toggles.cql_bundle {
                    errors.retain(|(key, _)| !matches!(*key, "host" | "port"));
                    if self.value("cql-bundle", cx).trim().is_empty() {
                        errors.push(("cql-bundle", "Choose a secure connect bundle".into()));
                    }
                    if self.value("user", cx).trim().is_empty() {
                        errors.push(("user", "Enter the database user".into()));
                    }
                }
                if self.engine == engine::Engine::SqlServer {
                    if self.toggles.managed_identity {
                        errors.extend(validation::managed_identity(|key| self.value(key, cx)));
                    } else if !self.toggles.aad_token
                        && !self.toggles.passwordless_sql()
                        && self.value("user", cx).trim().is_empty()
                    {
                        errors.push(("user", "Enter a SQL Server login".into()));
                    }
                    if self.needs_fresh_sql_secret() && self.value("password", cx).is_empty() {
                        errors.push((
                            "password",
                            if self.toggles.aad_token {
                                "Enter an access token"
                            } else {
                                "Enter the SQL Server password"
                            }
                            .into(),
                        ));
                    }
                }
                errors
            }
            Kind::Credentials(settings) => validation::credentials(
                settings.state,
                self.mode,
                &self.value("password", cx),
                &self.value("confirm", cx),
                self.acknowledged,
            ),
            _ => Vec::new(),
        }
    }
    /// A summary error when `action` must not run with the current input.
    fn blocking_errors(&self, action: FormAction, cx: &App) -> Option<String> {
        if matches!(
            action,
            FormAction::ConfirmReset | FormAction::Recover | FormAction::Delete
        ) {
            return None;
        }
        let errors = self.field_errors(cx);
        match errors.len() {
            0 => None,
            1 => Some(errors[0].1.clone()),
            count => Some(format!("Fix the {count} highlighted fields")),
        }
    }
    fn field_visible(&self, key: &str) -> bool {
        match &self.kind {
            Kind::Bastions(state) => bastions::field_visible(state.auth(), key),
            Kind::Credentials(settings) => {
                !self.confirm_reset
                    && (settings.state == DevelopmentCredentialState::NeedsUnlock
                        || self.mode == DevelopmentStorageMode::EncryptedSqlite)
            }
            Kind::Connection { id } if key == "pg-service" => {
                id.is_none() && self.engine == engine::Engine::Postgres
            }
            Kind::Connection { .. } if !self.toggles.shows(self.engine, key) => false,
            Kind::Connection { .. }
                if self.engine == engine::Engine::Postgres
                    && (render::TLS_FILES.contains(&key) || key == "server-name")
                    && self.tls == DevelopmentTlsMode::Disable =>
            {
                false
            }
            _ if key.starts_with("tunnel-") => {
                self.tunnel.as_ref().is_some_and(|tunnel| tunnel.enabled)
            }
            _ => true,
        }
    }
    fn activate(&mut self, action: FormAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            if matches!(action, FormAction::Cancel)
                && let Some(state) = &self.diagnosis
                && state.running()
            {
                state.cancel();
                self.note("Cancelling connection test…");
                cx.notify();
            }
            return;
        }
        if matches!(action, FormAction::Test) {
            if let Some(errors) = self.blocking_errors(action, cx) {
                self.attempted = true;
                self.fail(errors);
                cx.notify();
                return;
            }
            self.test_connection(cx);
            return;
        }
        if let Kind::Bastions(state) = &self.kind {
            match action {
                FormAction::Bastion(action) => self.activate_bastion(action, window, cx),
                FormAction::Submit if state.editing() => self.save_bastion(window, cx),
                FormAction::Cancel => cx.emit(if self.bastions_changed() {
                    FormEvent::Saved
                } else {
                    FormEvent::Cancelled
                }),
                _ => {}
            }
            return;
        }
        if let Some(state) = &mut self.diagnosis {
            state.invalidate();
            self.message = None;
        }
        match action {
            FormAction::ImportService => {
                self.import_service(window, cx);
                return;
            }
            FormAction::ImportUri => {
                self.import_uri(window, cx);
                return;
            }
            FormAction::ScanProject => {
                if !self.busy && self.engine_selectable() {
                    cx.emit(FormEvent::ScanProject);
                }
                return;
            }
            FormAction::Cancel => {
                if self.confirm_reset {
                    self.confirm_reset = false;
                    self.message = None;
                    cx.notify();
                } else if self.dismissible() {
                    cx.emit(FormEvent::Cancelled);
                }
                return;
            }
            FormAction::Acknowledge => {
                self.acknowledged = !self.acknowledged;
                cx.notify();
                return;
            }
            FormAction::Discard => {
                cx.emit(FormEvent::ConfirmedDiscard);
                return;
            }
            FormAction::Mode(mode) => {
                if self.mode != mode {
                    self.acknowledged = false;
                }
                self.mode = mode;
                cx.notify();
                return;
            }
            FormAction::Environment(value) => {
                self.environment = value;
                cx.notify();
                return;
            }
            FormAction::Safe(value) => {
                self.safe = value;
                cx.notify();
                return;
            }
            FormAction::Tls(value) => {
                self.tls = value;
                cx.notify();
                return;
            }
            FormAction::MySqlTls(mode) => {
                self.toggles.mysql_tls = Some(mode);
                if mode != MySqlTlsMode::VerifyIdentity {
                    self.toggles.mysql_clear_password = false;
                }
                cx.notify();
                return;
            }
            FormAction::ReadOnly => {
                self.read_only = !self.read_only;
                cx.notify();
                return;
            }
            FormAction::Favorite => {
                self.favorite = !self.favorite;
                cx.notify();
                return;
            }
            FormAction::Tunnel => {
                if let Some(tunnel) = self.tunnel.as_mut() {
                    tunnel.enabled = !tunnel.enabled;
                }
                cx.notify();
                return;
            }
            FormAction::Engine(value) => {
                self.select_engine(value, window, cx);
                cx.notify();
                return;
            }
            FormAction::EngineToggle(toggle) => {
                let old = self.toggles.clickhouse_port();
                let was_managed = self.toggles.managed_identity;
                let was_gss = self.toggles.pg_gss_encryption;
                self.toggles.flip(toggle);
                if self.toggles.pg_gss_encryption {
                    self.tls = DevelopmentTlsMode::Disable;
                } else if was_gss || (toggle == engine::Toggle::PgTicket && self.toggles.pg_ticket)
                {
                    self.tls = DevelopmentTlsMode::VerifyFull;
                }
                if toggle == engine::Toggle::AlwaysEncrypted {
                    self.replace_field("sql-key-password", String::new(), window, cx);
                }
                if toggle == engine::Toggle::CqlBundle {
                    if self.toggles.cql_bundle {
                        self.replace_field("user", "token".into(), window, cx);
                    } else {
                        self.replace_field("user", String::new(), window, cx);
                        self.replace_field("host", String::new(), window, cx);
                    }
                }

                if was_managed != self.toggles.managed_identity {
                    self.replace_field("user", String::new(), window, cx);
                }
                if matches!(toggle, engine::Toggle::Https | engine::Toggle::ChNative)
                    && self.value("port", cx).trim() == old
                {
                    self.replace_field("port", self.toggles.clickhouse_port().into(), window, cx);
                }
                if toggle == engine::Toggle::CreateFile && !self.toggles.create_file {
                    self.replace_field("copy-source", String::new(), window, cx);
                    self.replace_field("copy-key", String::new(), window, cx);
                    self.replace_field("copy-cipher", String::new(), window, cx);
                }
                if toggle == engine::Toggle::RedisCluster {
                    self.replace_field("sentinel-password", String::new(), window, cx);
                }
                if matches!(
                    toggle,
                    engine::Toggle::PgTicket
                        | engine::Toggle::PgPassfile
                        | engine::Toggle::AlwaysEncrypted
                        | engine::Toggle::CqlBundle
                        | engine::Toggle::EntraToken
                        | engine::Toggle::AzureCli
                        | engine::Toggle::ManagedIdentity
                        | engine::Toggle::Kerberos
                        | engine::Toggle::SqlCipher
                        | engine::Toggle::CipherRawKey
                ) {
                    self.replace_field("password", String::new(), window, cx);
                    self.update_engine_labels(cx);
                }
                cx.notify();
                return;
            }
            FormAction::TunnelVia(index) => {
                if let Some(tunnel) = self.tunnel.as_mut()
                    && let Some((id, _)) = tunnel.choices.get(index)
                {
                    tunnel.bastion = Some(id.clone());
                }
                cx.notify();
                return;
            }
            FormAction::Reset => {
                self.confirm_reset = true;
                self.message = None;
                cx.notify();
                return;
            }
            FormAction::RetryKeychain => {
                self.retry_keychain(cx);
                return;
            }
            FormAction::Pick(key) => {
                let picker = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: false,
                    prompt: None,
                });
                self.task = Some(cx.spawn_in(window, async move |this, cx| {
                    if let Ok(Ok(Some(paths))) = picker.await
                        && let Some(path) = paths.first()
                    {
                        let text = path.to_string_lossy().into_owned();
                        let _ = this.update_in(cx, |this, window, cx| {
                            if let Some(field) = this.fields.iter().find(|field| field.key == key) {
                                field
                                    .editor
                                    .update(cx, |editor, cx| editor.set_text(text, window, cx));
                            }
                            cx.notify();
                        });
                    }
                }));
                return;
            }
            _ => {}
        }
        if matches!(self.kind, Kind::Rename) {
            let name = self.value("name", cx);
            if name.trim().is_empty() {
                self.fail("Enter a query name");
                cx.notify();
                return;
            }
            cx.emit(FormEvent::Renamed(name));
            return;
        }
        if matches!(self.kind, Kind::OpenTable) {
            let schema = self.value("schema", cx);
            let table = self.value("table", cx);
            if [&schema, &table]
                .iter()
                .any(|value| value.is_empty() || value.len() > 256 || value.contains('\0'))
            {
                self.fail("Enter a schema and table name (at most 256 bytes each)");
                cx.notify();
            } else {
                cx.emit(FormEvent::OpenTable { schema, table });
            }
            return;
        }
        if let Some(errors) = self.blocking_errors(action, cx) {
            self.attempted = true;
            self.fail(errors);
            cx.notify();
            return;
        }
        let backend = self.host.backend.clone();
        let password = self.value("password", cx);
        let mode = self.mode;
        // Only Encrypted SQLite takes a password; never send a stray one.
        let storage_password = (mode == DevelopmentStorageMode::EncryptedSqlite
            && !password.is_empty())
        .then(|| password.clone());
        let job: FormJob = match &self.kind {
            Kind::Connection { id } => {
                let form = match self.engine_input(cx) {
                    Ok(form) => form,
                    Err(error) => {
                        self.fail(error);
                        cx.notify();
                        return;
                    }
                };
                let id = id.clone();
                let create = id.is_none()
                    && self.engine == engine::Engine::Sqlite
                    && self.toggles.create_file;
                let source = if create {
                    let source = self.value("copy-source", cx);
                    let key = self.value("copy-key", cx);
                    let cipher_options = self.value("copy-cipher", cx);
                    if source.trim().is_empty()
                        && (!key.is_empty() || !cipher_options.trim().is_empty())
                    {
                        self.fail("Choose a source file or clear its key and options");
                        cx.notify();
                        return;
                    }
                    (!source.trim().is_empty()).then_some(SqliteCopySource {
                        path: source,
                        key,
                        cipher_options,
                    })
                } else {
                    None
                };
                let secondary = self.secondary_password(cx);
                let password = if self.shows_field("password") {
                    password
                } else {
                    String::new()
                };
                let organization = DevelopmentConnectionOrganization {
                    folder: self.value("folder", cx),
                    is_favorite: self.favorite,
                    color: self.value("color", cx),
                    project: self.value("project", cx),
                };
                Box::pin(async move {
                    if create
                        && let DevelopmentEngineConnection::SQLite(sqlite) = &form
                        && let Err(error) = backend
                            .create_sqlite_from(
                                sqlite.clone(),
                                password.clone(),
                                secondary.clone(),
                                source,
                            )
                            .await
                    {
                        return (None, Err(error));
                    }
                    match backend
                        .save_engine_with_credentials(id, form, password, secondary, organization)
                        .await
                    {
                        Ok(connection) => {
                            let id = connection.id;
                            (Some(id), Ok(None))
                        }
                        Err(error) if create => (
                            None,
                            Err(format!(
                                "The database file was created. Turn off Create new file before saving again. {error}"
                            )),
                        ),
                        Err(error) => (None, Err(error)),
                    }
                })
            }
            Kind::Credentials(settings) => {
                let state = settings.state;
                Box::pin(async move {
                    let result = if matches!(action, FormAction::ConfirmReset) {
                        backend.reset_development_credentials(true).await
                    } else if matches!(action, FormAction::Recover) {
                        backend.recover_development_credentials().await
                    } else if state == DevelopmentCredentialState::NeedsUnlock {
                        backend.unlock_development_credentials(password).await
                    } else if state == DevelopmentCredentialState::NeedsOnboarding {
                        backend
                            .configure_development_credentials(mode, storage_password)
                            .await
                    } else {
                        backend
                            .change_development_credentials(mode, storage_password, true)
                            .await
                    };
                    (None, result.map(|_| None))
                })
            }
            Kind::Delete(id) => {
                let id = id.clone();
                Box::pin(async move {
                    (
                        None,
                        backend
                            .delete_development_connection(id)
                            .await
                            .map(|_| None),
                    )
                })
            }
            _ => return,
        };
        self.busy = true;
        for field in &self.fields {
            field
                .editor
                .update(cx, |editor, _| editor.set_read_only(true));
        }
        self.message = None;
        let work = self.host.runtime.spawn(job);
        self.task = Some(cx.spawn(async move |this, cx| {
            let (saved_id, result) = work
                .await
                .unwrap_or((None, Err("Operation could not finish".into())));
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                for field in &this.fields {
                    field
                        .editor
                        .update(cx, |editor, _| editor.set_read_only(false));
                }
                if let (Some(saved), Kind::Connection { id }) = (saved_id, &mut this.kind) {
                    *id = Some(saved);
                }
                match result {
                    Ok(None) => cx.emit(FormEvent::Saved),
                    Ok(Some(message)) => this.note(message),
                    Err(error) => this.fail(error),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    /// Reads credential settings again; the backend retries the Keychain
    /// read, so access granted since the form opened clears the notice.
    fn retry_keychain(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.kind, Kind::Credentials(_)) {
            return;
        }
        let backend = self.host.backend.clone();
        self.busy = true;
        self.message = None;
        let work = self
            .host
            .runtime
            .spawn(async move { backend.development_settings().await });
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = match work.await {
                Ok(result) => result.map(|settings| settings.keychain_unavailable),
                Err(_) => Err("Keychain check could not finish".into()),
            };
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                if let (Ok(unavailable), Kind::Credentials(settings)) = (&result, &mut this.kind) {
                    settings.keychain_unavailable = unavailable.clone();
                }
                let (text, tone) = keychain_retry_message(result);
                this.say(text, tone);
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn button(
        &mut self,
        label: impl Into<SharedString>,
        action: FormAction,
        selected: bool,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let label = label.into();
        // A changed toggle label must not replace its element or focus handle.
        let key = match action {
            FormAction::ReadOnly => "Read-only".to_owned(),
            FormAction::Favorite => "Favorite".to_owned(),
            FormAction::Cancel => "Cancel".to_owned(),
            FormAction::Submit => "Submit".to_owned(),
            FormAction::Acknowledge => "Acknowledge".to_owned(),
            FormAction::Tunnel => "SSH tunnel".to_owned(),
            FormAction::TunnelVia(index) => format!("tunnel-via-{index}"),
            FormAction::Engine(engine) => format!("engine-{}", engine.label()),
            FormAction::EngineToggle(toggle) => format!("engine-toggle-{toggle:?}"),
            FormAction::MySqlTls(mode) => format!("mysql-tls-{mode:?}"),
            FormAction::Mode(mode) => format!("mode-{mode:?}"),
            FormAction::Bastion(bastions::Action::ClearPassphrase) => "Clear passphrase".to_owned(),
            FormAction::Bastion(bastions::Action::Row(op, index)) => {
                format!("bastion-{op:?}-{index}")
            }
            FormAction::Bastion(action) => format!("bastion-{action:?}"),
            _ => label.to_string(),
        };
        let focus = self
            .controls
            .entry(key.clone())
            .or_insert_with(|| cx.focus_handle())
            .clone();
        let enabled = !self.busy
            || (matches!(action, FormAction::Cancel)
                && self
                    .diagnosis
                    .as_ref()
                    .is_some_and(diagnosis::State::running));
        let choice = matches!(
            action,
            FormAction::Mode(_)
                | FormAction::Environment(_)
                | FormAction::Safe(_)
                | FormAction::Tls(_)
                | FormAction::MySqlTls(_)
                | FormAction::TunnelVia(_)
                | FormAction::Engine(_)
                | FormAction::Bastion(bastions::Action::Auth(_))
        );
        let toggle = matches!(
            action,
            FormAction::ReadOnly
                | FormAction::Favorite
                | FormAction::Tunnel
                | FormAction::Acknowledge
                | FormAction::EngineToggle(_)
                | FormAction::Bastion(bastions::Action::ClearPassphrase)
        );
        // File choosers sit inside their field's well as a folder icon; the
        // label stays the AX name and tooltip.
        let pick = matches!(action, FormAction::Pick(_));
        let weak = cx.weak_entity();
        let element = if choice {
            render::chip(key, label, selected, enabled, chip_dot(action))
        } else if pick {
            crate::ui::icon_button(key, label, "icons/folder.svg", enabled)
        } else if toggle {
            render::toggle_row(key, label, selected, enabled)
        } else {
            crate::ui::button(key, label, variant(action), enabled)
        };
        element
            .role(if choice {
                Role::RadioButton
            } else if toggle {
                Role::CheckBox
            } else {
                Role::Button
            })
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(enabled)
            .when(enabled, |button| {
                button
                    .relative()
                    .child(self.navigation.target(move |_| focus.clone()))
            })
            .a11y_synthetic_children(move |builder| {
                if choice || toggle {
                    builder.parent_node().set_toggled(Toggled::from(selected));
                }
                if !enabled {
                    builder.parent_node().set_disabled();
                }
            })
            .when(enabled, |element| {
                element.on_click(
                    cx.listener(move |this, _, window, cx| this.activate(action, window, cx)),
                )
            })
            .on_a11y_action(Action::Click, move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.activate(action, window, cx));
            })
            .into_any_element()
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // The focused editor owns composition keys. In particular Escape must
        // cancel marked input before it can dismiss the connection form.
        if self.fields.iter().any(|field| {
            field.editor.focus_handle(cx).is_focused(window)
                && field.editor.update(cx, |editor, cx| {
                    gpui::EntityInputHandler::marked_text_range(editor, window, cx).is_some()
                })
        }) {
            return;
        }
        if event.keystroke.key == "escape" {
            self.activate(FormAction::Cancel, window, cx);
            cx.stop_propagation();
        }
        if event.keystroke.key == "enter"
            && !event.keystroke.modifiers.modified()
            && !self.confirm_reset
            && (matches!(&self.kind, Kind::OpenTable | Kind::Rename)
                || matches!(&self.kind, Kind::Credentials(s) if s.state == DevelopmentCredentialState::NeedsUnlock))
            && self
                .fields
                .iter()
                .any(|field| field.editor.focus_handle(cx).is_focused(window))
        {
            self.activate(FormAction::Submit, window, cx);
            cx.stop_propagation();
        }
        if event.keystroke.key == "tab" {
            self.navigation
                .advance(event.keystroke.modifiers.shift, window, cx);
            cx.notify();
            cx.stop_propagation();
        }
    }
}
/// Button weight follows what the action does.
fn variant(action: FormAction) -> crate::ui::Variant {
    use crate::ui::Variant;
    match action {
        FormAction::Submit => Variant::Primary,
        FormAction::Delete | FormAction::Discard | FormAction::ConfirmReset => Variant::Danger,
        FormAction::Cancel | FormAction::Reset | FormAction::Bastion(bastions::Action::Back) => {
            Variant::Ghost
        }
        _ => Variant::Secondary,
    }
}
/// Environment choices carry their signal colour.
fn chip_dot(action: FormAction) -> Option<u32> {
    match action {
        FormAction::Environment(environment) => Some(crate::style::env(Some(environment))),
        _ => None,
    }
}
/// The standing notice on the credentials page while the Keychain is
/// unreadable. `reason` is the backend's fixed, secret-free text.
fn keychain_notice(reason: &str) -> String {
    format!(
        "{}. Connections and drafts still load, but saved passwords cannot be used until dbunk can read the keychain.",
        reason.trim().trim_end_matches('.')
    )
}
/// Outcome of a Keychain retry: the still-unavailable reason, or a load error.
fn keychain_retry_message(result: Result<Option<String>, String>) -> (String, Tone) {
    match result {
        Ok(None) => (
            "Keychain access restored. Saved passwords can be used again.".into(),
            Tone::Success,
        ),
        Ok(Some(reason)) => (
            format!("Keychain is still unavailable: {}", reason.trim()),
            Tone::Error,
        ),
        Err(error) => (error, Tone::Error),
    }
}
fn number(value: Option<u32>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}
/// Defaults describe the selected profile capability; choosing a form never
/// saves credentials or opens a connection.
fn connection_defaults(kind: Option<NativeProfileKind>) -> DevelopmentPostgresConnection {
    let general = kind == Some(NativeProfileKind::GeneralPostgres);
    DevelopmentPostgresConnection {
        name: "Local PostgreSQL".into(),
        host: "127.0.0.1".into(),
        port: if general { 5432 } else { 15432 },
        database: if general { "postgres" } else { "dbunk_demo" }.into(),
        user: if general { "postgres" } else { "dbunk" }.into(),
        environment: DevelopmentEnvironment::Development,
        safe_mode: DevelopmentSafeMode::Protected,
        read_only: false,
        tls: DevelopmentTlsOptions {
            mode: if general {
                DevelopmentTlsMode::Prefer
            } else {
                DevelopmentTlsMode::Disable
            },
            ..Default::default()
        },
        driver_options: Default::default(),
        ssh_tunnel: None,
    }
}

#[cfg(test)]
mod defaults_tests {
    use super::*;

    #[test]
    fn keychain_retry_reports_restored_access_and_keeps_failures_loud() {
        let (text, tone) = keychain_retry_message(Ok(None));
        assert_eq!(tone, Tone::Success);
        assert!(text.contains("restored"), "{text}");
        let denied = "Credential Keychain access was denied or locked; unlock it and retry";
        let (text, tone) = keychain_retry_message(Ok(Some(denied.into())));
        assert_eq!(tone, Tone::Error);
        assert!(text.ends_with(denied), "{text}");
        let (text, tone) = keychain_retry_message(Err("Native backend is closing".into()));
        assert_eq!(
            (text.as_str(), tone),
            ("Native backend is closing", Tone::Error)
        );
    }

    #[test]
    fn keychain_notice_keeps_the_reason_and_one_full_stop() {
        let notice = keychain_notice("Credential Keychain is unavailable; retry the operation.");
        assert!(
            notice.starts_with("Credential Keychain is unavailable; retry the operation. "),
            "{notice}"
        );
        assert!(!notice.contains(".."), "{notice}");
    }

    #[test]
    fn general_defaults_do_not_embed_the_fixture_database_or_port() {
        let general = connection_defaults(Some(NativeProfileKind::GeneralPostgres));
        assert_eq!(general.tls.mode, DevelopmentTlsMode::Prefer);
        assert_eq!(
            (
                general.port,
                general.database.as_str(),
                general.user.as_str()
            ),
            (5432, "postgres", "postgres")
        );
        for kind in [None, Some(NativeProfileKind::OwnedFixtures)] {
            let fixture = connection_defaults(kind);
            assert_eq!(fixture.tls.mode, DevelopmentTlsMode::Disable);
            assert_eq!(
                (
                    fixture.port,
                    fixture.database.as_str(),
                    fixture.user.as_str()
                ),
                (15432, "dbunk_demo", "dbunk")
            );
        }
    }
}
