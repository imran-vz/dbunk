//! URI import is an atomic form prefill, never a connection operation.
use super::*;
use dbunk_lib::backend::{
    connection_provider::{self as provider, Route},
    connection_uri::{ParsedPostgresService, PostgresImport, ServiceRequest},
};
use gpui::EntityInputHandler;

/// Pasted settings alone never authorize a system ticket. A subsequent
/// non-Kerberos import also clears the previous service name.
fn imported_ticket(selected: bool, service: Option<&str>) -> Result<bool, &'static str> {
    match (selected, service) {
        (false, Some(_)) => Err("Select Kerberos ticket before importing this connection"),
        (_, None) => Ok(false),
        (true, Some(_)) => Ok(true),
    }
}

// Decide before replacing any fields, including credentials. Never carry a
// plaintext-first choice across imports unless the new profile requests it.
fn imported_tls(
    current: DevelopmentTlsMode,
    binding_required: bool,
    requested: Option<DevelopmentTlsMode>,
    defaulted: bool,
) -> Result<DevelopmentTlsMode, &'static str> {
    use DevelopmentTlsMode::*;
    let required = matches!(current, Require | VerifyCa | VerifyFull);
    match requested {
        Some(Allow) if required || binding_required => Err(
            "Allow tries plaintext first and may expose credentials. Review TLS and channel binding before importing.",
        ),
        Some(_) if defaulted && required => Ok(current),
        Some(mode) => Ok(mode),
        None if current == Allow => Ok(Prefer),
        None => Ok(current),
    }
}

impl Form {
    pub(super) fn import_service(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.kind, Kind::Connection { id: None })
            || self.engine != engine::Engine::Postgres
            || self.busy
        {
            return;
        }
        let service = self.value("pg-service", cx).trim().to_owned();
        if service.is_empty() {
            self.fail("Enter a service name before choosing the file");
            cx.notify();
            return;
        }
        if self.fields.iter().any(|field| {
            field
                .editor
                .update(cx, |e, cx| e.marked_text_range(window, cx).is_some())
        }) {
            self.fail("Finish text composition before importing");
            cx.notify();
            return;
        }
        match ServiceRequest::new(service) {
            Ok(request) => self.pick_service(request, window, cx),
            Err(error) => {
                self.fail(error);
                cx.notify();
            }
        }
    }

    fn pick_service(
        &mut self,
        service: ServiceRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = service.name().to_owned();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        self.busy = true;
        self.message = None;
        for field in &self.fields {
            field
                .editor
                .update(cx, |editor, _| editor.set_read_only(true));
        }
        cx.notify();
        let runtime = self.host.runtime.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(paths))) if paths.len() == 1 => runtime
                    .spawn_blocking(move || service.read(&paths[0]))
                    .await
                    .unwrap_or_else(|_| Err("Could not import the service".into()))
                    .map(Some),
                Ok(Ok(_)) => Ok(None),
                _ => Err("Could not choose the service file".into()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                for field in &this.fields {
                    field
                        .editor
                        .update(cx, |editor, _| editor.set_read_only(false));
                }
                match result {
                    Ok(Some(parsed)) => match this.apply_postgres(parsed, name, window, cx) {
                        Ok(()) => {
                            this.note("Service imported. Review the settings before connecting")
                        }
                        Err(error) => this.fail(error),
                    },
                    Ok(None) => {}
                    Err(error) => this.fail(error),
                }
                cx.notify();
            });
        }));
    }

    fn apply_postgres(
        &mut self,
        parsed: ParsedPostgresService,
        service: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let mode = imported_tls(
            if self.toggles.pg_gss_encryption {
                DevelopmentTlsMode::VerifyFull
            } else {
                self.tls
            },
            self.value("channel-binding", cx).trim() == "require",
            Some(parsed.tls.mode),
            parsed.tls_defaulted,
        )?;
        if parsed.driver_options.gss_encryption && !self.toggles.pg_gss_encryption {
            return Err("Select Kerberos ticket and GSS encryption before importing");
        }
        self.toggles.pg_ticket = imported_ticket(
            self.toggles.pg_ticket,
            parsed.driver_options.kerberos_service.as_deref(),
        )?;
        // A pasted path is not consent to read a local credential file.
        self.toggles.pg_passfile = false;
        self.toggles.pg_gss_encryption = parsed.driver_options.gss_encryption;
        self.read_only |= parsed.read_only;
        self.replace_field("pg-service", service, window, cx);
        let options = parsed.driver_options;
        self.tls = mode;
        for (key, text) in [
            ("host", parsed.host),
            ("port", parsed.port.to_string()),
            ("user", parsed.user),
            ("database", parsed.database),
            ("password", parsed.password.unwrap_or_default()),
            ("root-cert", parsed.tls.root_cert_path.unwrap_or_default()),
            (
                "client-cert",
                parsed.tls.client_cert_path.unwrap_or_default(),
            ),
            ("client-key", parsed.tls.client_key_path.unwrap_or_default()),
            ("server-name", parsed.tls.server_name.unwrap_or_default()),
            ("pg-hosts", options.alternate_hosts.unwrap_or_default()),
            ("pg-passfile", options.passfile.unwrap_or_default()),
            (
                "pg-kerberos",
                options
                    .kerberos_service
                    .unwrap_or_else(|| "postgres".into()),
            ),
            (
                "pg-negotiation",
                options.ssl_negotiation.unwrap_or_default(),
            ),
            (
                "pg-min-protocol",
                options.ssl_min_protocol_version.unwrap_or_default(),
            ),
            (
                "pg-max-protocol",
                options.ssl_max_protocol_version.unwrap_or_default(),
            ),
            (
                "channel-binding",
                options.channel_binding.unwrap_or_default(),
            ),
            (
                "application-name",
                options.application_name.unwrap_or_default(),
            ),
            ("time-zone", options.time_zone.unwrap_or_default()),
            ("lock-timeout", number(options.lock_timeout_ms)),
            ("statement-timeout", number(options.statement_timeout_ms)),
            (
                "idle-timeout",
                number(options.idle_in_transaction_timeout_ms),
            ),
            ("connect-timeout", number(options.connect_timeout_ms)),
            ("keepalive", number(options.keepalive_seconds)),
            ("pg-keepalive-count", number(options.keepalive_count)),
            (
                "pg-keepalive-interval",
                number(options.keepalive_interval_seconds),
            ),
            ("pg-keepalives", number(options.keepalives.map(u32::from))),
            (
                "search-path",
                options.default_search_path.unwrap_or_default().join(", "),
            ),
            ("role", options.default_role.unwrap_or_default()),
            (
                "pg-target",
                options.target_session_attrs.unwrap_or_default(),
            ),
            ("pg-balance", options.load_balance_hosts.unwrap_or_default()),
        ] {
            self.replace_field(key, text, window, cx);
        }
        Ok(())
    }

    pub(super) fn import_uri(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.kind, Kind::Connection { id: None }) {
            return;
        }
        if self.fields.iter().any(|field| {
            field.editor.update(cx, |editor, cx| {
                editor.marked_text_range(window, cx).is_some()
            })
        }) {
            self.fail("Finish text composition before importing a URI");
            cx.notify();
            return;
        }
        match crate::connection_uri::clipboard(cx) {
            Ok(source) => self.import_text(&source, window, cx),
            Err(error) => {
                self.fail(error);
                cx.notify();
            }
        }
    }

    /// Fills the form from one connection string. The text is never stored.
    pub(super) fn import_text(
        &mut self,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A pasted `.env` line is read as its value, and the engine follows
        // the string, so the user need not pick one first.
        let text = provider::unwrap_assignment(source);
        let scheme = provider::scheme(text.trim());
        if let Some(reason) = scheme.as_deref().and_then(provider::unsupported) {
            self.fail(reason);
            cx.notify();
            return;
        }
        let pasted = match scheme.as_deref() {
            Some(scheme) if provider::is_postgres(scheme) => Some(engine::Engine::Postgres),
            _ => crate::connection_uri::read_driver(text)
                .ok()
                .map(|parsed| engine::Engine::of(&parsed.settings)),
        };
        if let Some(engine) = pasted {
            self.select_engine(engine, window, cx);
        }
        if self.engine != engine::Engine::Postgres {
            match crate::connection_uri::read_driver(text) {
                Ok(parsed) if engine::Engine::of(&parsed.settings) == self.engine => {
                    let settings = &parsed.settings;
                    let values = engine::initial_values(settings);
                    self.toggles = engine::Toggles::from_settings(settings);
                    self.read_only |= engine::Policy::of(settings).read_only;
                    let keys = self
                        .fields
                        .iter()
                        .map(|field| field.key)
                        .filter(|key| {
                            self.engine.shows(key)
                                && !key.starts_with("tunnel-")
                                && !matches!(
                                    *key,
                                    "name" | "folder" | "color" | "project" | "pg-service"
                                )
                        })
                        .collect::<Vec<_>>();
                    for key in keys {
                        let value = match key {
                            "password" => parsed.password.clone(),
                            "sentinel-password" => parsed.sentinel_password.clone(),
                            _ => values
                                .iter()
                                .find(|(name, _)| *name == key)
                                .map(|(_, v)| v.clone())
                                .unwrap_or_default(),
                        };
                        if !value.is_empty()
                            || !self.value(key, cx).is_empty()
                            || matches!(
                                key,
                                "password"
                                    | "sentinel-password"
                                    | "sql-key-password"
                                    | "attachment-keys"
                                    | "copy-key"
                            )
                        {
                            self.replace_field(key, value, window, cx);
                        }
                    }
                    self.update_engine_labels(cx);
                    match self.recognize_import(false, window, cx) {
                        Some(note) => self.note(note),
                        None => self.note("Connection imported. Review the host, credentials and TLS before connecting."),
                    }
                }
                Ok(parsed) => self.fail(format!(
                    "Select {} before importing this connection",
                    parsed.settings.engine()
                )),
                Err(error) => self.fail(error),
            }
            cx.notify();
            return;
        }
        let parsed = match crate::connection_uri::read(text) {
            Ok(PostgresImport::Uri(parsed)) => *parsed,
            Ok(PostgresImport::Settings(parsed)) => {
                let defaulted = parsed.tls_defaulted;
                match self.apply_postgres(*parsed, String::new(), window, cx) {
                    Ok(()) => match self.recognize_import(defaulted, window, cx) {
                        Some(note) => self.note(note),
                        None => {
                            self.note("Connection imported. Review the settings before connecting")
                        }
                    },
                    Err(error) => self.fail(error),
                }
                cx.notify();
                return;
            }
            Ok(PostgresImport::Service(service)) => {
                self.pick_service(service, window, cx);
                return;
            }
            Err(error) => {
                self.fail(error);
                cx.notify();
                return;
            }
        };
        let mode = match imported_tls(
            if self.toggles.pg_gss_encryption {
                DevelopmentTlsMode::VerifyFull
            } else {
                self.tls
            },
            self.value("channel-binding", cx).trim() == "require",
            parsed.tls_mode,
            false,
        ) {
            Ok(mode) => mode,
            Err(error) => {
                self.fail(error);
                cx.notify();
                return;
            }
        };
        let tls_defaulted = parsed.tls_mode.is_none();
        self.toggles.pg_ticket = false;
        self.toggles.pg_gss_encryption = false;
        // A pasted path is not consent to read a local credential file.
        self.toggles.pg_passfile = false;
        // The complete parse succeeds before any field changes. Fresh buffers
        // prevent repeated imports from retaining earlier passwords in undo.
        for (key, value) in [
            ("host", parsed.host),
            ("pg-service", String::new()),
            ("pg-target", parsed.target_session_attrs.unwrap_or_default()),
            ("pg-balance", parsed.load_balance_hosts.unwrap_or_default()),
            ("pg-hosts", parsed.alternate_hosts.unwrap_or_default()),
            ("pg-passfile", String::new()),
            ("pg-kerberos", "postgres".into()),
            ("pg-negotiation", parsed.ssl_negotiation.unwrap_or_default()),
            (
                "pg-min-protocol",
                parsed.ssl_min_protocol_version.unwrap_or_default(),
            ),
            (
                "pg-max-protocol",
                parsed.ssl_max_protocol_version.unwrap_or_default(),
            ),
            ("port", parsed.port.to_string()),
            ("database", parsed.database),
            ("user", parsed.user),
        ] {
            self.replace_field(key, value, window, cx);
        }
        for (key, value) in [
            ("keepalive", Some(number(parsed.keepalive_seconds))),
            ("pg-keepalive-count", Some(number(parsed.keepalive_count))),
            (
                "pg-keepalive-interval",
                Some(number(parsed.keepalive_interval_seconds)),
            ),
            (
                "pg-keepalives",
                Some(number(parsed.keepalives.map(u32::from))),
            ),
            ("channel-binding", parsed.channel_binding),
            ("application-name", parsed.application_name),
            (
                "connect-timeout",
                parsed.connect_timeout_ms.map(|v| v.to_string()),
            ),
        ] {
            if let Some(text) = value {
                self.replace_field(key, text, window, cx);
            }
        }
        // An imported endpoint must never inherit another host's password or
        // client certificate, even on a second import into the same form.
        self.replace_field("password", parsed.password.unwrap_or_default(), window, cx);
        self.replace_field(
            "server-name",
            parsed.server_name.unwrap_or_default(),
            window,
            cx,
        );
        for key in ["root-cert", "client-cert", "client-key"] {
            self.replace_field(key, String::new(), window, cx);
        }
        self.tls = mode;
        let recognized = self.recognize_import(tls_defaulted, window, cx);
        if let Some(note) = recognized.filter(|_| parsed.ignored_params.is_empty()) {
            self.note(note);
        } else if parsed.ignored_params.is_empty() {
            self.note("URI imported. Review fields before Test or Save");
        } else {
            // A malformed query can put credentials in a parameter name.
            self.note("Some URI settings were not imported. Review the connection before saving");
        }
        cx.notify();
    }

    /// Tunes freshly imported fields for a recognised hosted provider and
    /// returns the note to show. Only an import calls this: typing a host
    /// never rewrites anything. Every change is visible in the form.
    fn recognize_import(
        &mut self,
        tls_defaulted: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let host = self.value("host", cx);
        let port = self.value("port", cx).trim().parse().unwrap_or(0);
        let recognized = provider::recognize(&host, port, &self.value("user", cx))?;
        let tuned = tune(
            &recognized,
            self.engine == engine::Engine::Postgres,
            &host,
            port,
        );
        if let Some((host, port)) = tuned.endpoint {
            self.replace_field("host", host, window, cx);
            self.replace_field("port", port.to_string(), window, cx);
        }
        if self.engine == engine::Engine::Postgres
            && tls_defaulted
            && !self.toggles.pg_gss_encryption
            && recognized.route != Route::Private
        {
            self.tls = stricter(self.tls, recognized.provider.default_tls());
        }
        // Replace a default name or one an earlier import chose, never one
        // the user typed.
        let name = self.value("name", cx);
        if name.trim().is_empty()
            || name.starts_with("Local ")
            || self.imported_name.as_deref() == Some(name.as_str())
        {
            let database = if self.shows_field("database") {
                self.value("database", cx)
            } else {
                String::new()
            };
            let name = import_name(&recognized, &database);
            self.replace_field("name", name.clone(), window, cx);
            self.imported_name = Some(name);
        }
        Some(tuned.note)
    }

    pub(super) fn replace_field(
        &mut self,
        key: &'static str,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self
            .fields
            .iter()
            .position(|field| field.key == key)
            .unwrap();
        let focused = self.fields[index]
            .editor
            .focus_handle(cx)
            .is_focused(window);
        let secret = matches!(
            key,
            "password" | "sentinel-password" | "sql-key-password" | "attachment-keys" | "copy-key"
        );
        let editor = self.field_editor(value, secret, window, cx);
        let field = &mut self.fields[index];
        if focused {
            window.focus(&editor.focus_handle(cx), cx);
        }
        field.accessible =
            cx.new(|cx| AccessibleEditor::field(editor.clone(), field.label, secret, cx));
        field.editor = editor;
    }
}

struct Tuned {
    /// A session endpoint to fill in place of the pasted one.
    endpoint: Option<(String, u16)>,
    note: String,
}

fn tune(recognized: &provider::Recognition, postgres: bool, host: &str, port: u16) -> Tuned {
    let name = recognized.provider.name();
    let endpoint = postgres
        .then(|| recognized.session_endpoint(host, port))
        .flatten();
    let detail = match (&endpoint, recognized.caution()) {
        (Some((_, port)), _) => format!(
            " The string pointed at the transaction pooler, so the session endpoint for the same database was filled in (port {port})."
        ),
        (None, Some(caution)) => format!(" {caution}."),
        (None, None) => String::new(),
    };
    Tuned {
        endpoint,
        note: format!("{name} connection imported.{detail} Review fields before Test or Save"),
    }
}

/// The stricter of the form's TLS mode and a provider's default. An import
/// never lowers verification.
fn stricter(current: DevelopmentTlsMode, wanted: DevelopmentTlsMode) -> DevelopmentTlsMode {
    if (wanted as u8) > (current as u8) {
        wanted
    } else {
        current
    }
}

fn import_name(recognized: &provider::Recognition, database: &str) -> String {
    let name = recognized.provider.name();
    match (&recognized.project, database.trim()) {
        (Some(project), _) => format!("{name} {project}"),
        (None, "") => name.to_owned(),
        (None, database) => format!("{name} {database}"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DevelopmentTlsMode::*, import_name, imported_ticket, imported_tls, provider, stricter, tune,
    };

    #[test]
    fn a_recognised_import_moves_off_the_transaction_pooler_only_for_postgres() {
        let host = "aws-0-ap-south-1.pooler.supabase.com";
        let pooled = provider::recognize(host, 6543, "postgres.abcdefghijklmnopqrst").unwrap();
        let tuned = tune(&pooled, true, host, 6543);
        assert_eq!(tuned.endpoint, Some((host.to_owned(), 5432)));
        assert!(tuned.note.starts_with("Supabase connection imported."));
        assert!(tuned.note.contains("port 5432"), "{}", tuned.note);
        assert_eq!(
            import_name(&pooled, "postgres"),
            "Supabase abcdefghijklmnopqrst"
        );

        // The dedicated pooler has no exact twin, so it only warns.
        let direct = "db.abcdefghijklmnopqrst.supabase.co";
        let dedicated = provider::recognize(direct, 6543, "postgres").unwrap();
        let tuned = tune(&dedicated, true, direct, 6543);
        assert_eq!(tuned.endpoint, None);
        assert!(tuned.note.contains("transaction pooler"), "{}", tuned.note);

        let redis = "eu1-fit-cat-30000.upstash.io";
        let upstash = provider::recognize(redis, 6379, "default").unwrap();
        let tuned = tune(&upstash, false, redis, 6379);
        assert_eq!(tuned.endpoint, None);
        assert_eq!(
            tuned.note,
            "Upstash connection imported. Review fields before Test or Save"
        );
        assert_eq!(import_name(&upstash, ""), "Upstash");
        assert_eq!(import_name(&upstash, " 0 "), "Upstash 0");
    }

    #[test]
    fn a_provider_default_never_lowers_tls() {
        assert_eq!(stricter(Prefer, VerifyFull), VerifyFull);
        assert_eq!(stricter(Disable, Require), Require);
        assert_eq!(stricter(VerifyFull, Require), VerifyFull);
        assert_eq!(stricter(VerifyCa, VerifyCa), VerifyCa);
    }

    #[test]
    fn only_explicit_ticket_consent_and_a_ticket_profile_enable_kerberos() {
        assert!(imported_ticket(false, Some("postgres")).is_err());
        assert!(imported_ticket(true, Some("postgres")).unwrap());
        assert!(!imported_ticket(true, None).unwrap());
        assert!(!imported_ticket(false, None).unwrap());
    }

    #[test]
    fn plaintext_first_is_explicit_and_cannot_override_required_tls() {
        for current in [Require, VerifyCa, VerifyFull] {
            assert!(imported_tls(current, false, Some(Allow), false).is_err());
            assert_eq!(
                imported_tls(current, false, Some(Prefer), true),
                Ok(current)
            );
        }
        assert!(imported_tls(Prefer, true, Some(Allow), false).is_err());
        for current in [Disable, Allow, Prefer] {
            assert_eq!(imported_tls(current, false, Some(Allow), false), Ok(Allow));
        }
        assert_eq!(imported_tls(Allow, false, None, false), Ok(Prefer));
        assert_eq!(
            imported_tls(Allow, false, Some(VerifyFull), false),
            Ok(VerifyFull)
        );
    }
}
