//! Per-engine transport controls and the bounded connection probe.
use super::engine::{Engine, Toggle};
use super::*;

impl Form {
    pub(super) fn transport_view(&mut self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        use render::{chip_row, choices, hint};
        let switches: &[(Toggle, &str)] = match self.engine {
            Engine::Sqlite => return None,
            Engine::Postgres if self.toggles.pg_ticket => {
                let gss = self.toggles.pg_gss_encryption;
                return Some(
                    choices("Kerberos transport")
                        .child(self.button(
                            "Use GSS encryption",
                            FormAction::EngineToggle(Toggle::PgGssEncryption),
                            gss,
                            cx,
                        ))
                        .child(hint(if gss {
                            "Requires encrypted GSSAPI. No TLS or plaintext fallback."
                        } else {
                            "Uses TLS with full certificate verification."
                        })),
                );
            }
            Engine::Postgres => {
                let mut row = chip_row();
                for (label, mode) in [
                    ("Disable", DevelopmentTlsMode::Disable),
                    ("Allow", DevelopmentTlsMode::Allow),
                    ("Prefer", DevelopmentTlsMode::Prefer),
                    ("Require", DevelopmentTlsMode::Require),
                    ("Verify CA", DevelopmentTlsMode::VerifyCa),
                    ("Verify full", DevelopmentTlsMode::VerifyFull),
                ] {
                    row =
                        row.child(self.button(label, FormAction::Tls(mode), self.tls == mode, cx));
                }
                return Some(choices("Mode").child(row).when(
                    self.tls == DevelopmentTlsMode::Allow,
                    |row| {
                        row.child(hint(
                            "Allow tries plaintext first and may expose credentials.",
                        ))
                    },
                ));
            }
            Engine::MySql => {
                let mut row = chip_row();
                let current = self.toggles.mysql_mode();
                for (label, mode) in [
                    ("Disabled", MySqlTlsMode::Disabled),
                    ("Preferred", MySqlTlsMode::Preferred),
                    ("Required", MySqlTlsMode::Required),
                    ("Verify CA", MySqlTlsMode::VerifyCa),
                    ("Verify identity", MySqlTlsMode::VerifyIdentity),
                ] {
                    row = row.child(self.button(
                        label,
                        FormAction::MySqlTls(mode),
                        current == mode,
                        cx,
                    ));
                }
                let note = match current {
                    MySqlTlsMode::Preferred => {
                        Some("Connects without TLS if the server does not offer it.")
                    }
                    MySqlTlsMode::Required => {
                        Some("Encrypts traffic without checking the server certificate.")
                    }
                    MySqlTlsMode::VerifyCa => Some("Checks the certificate chain only."),
                    _ => None,
                };
                return Some(
                    choices("Mode")
                        .child(row)
                        .when_some(note, |row, note| row.child(hint(note))),
                );
            }
            Engine::ClickHouse if self.toggles.clickhouse_native => {
                &[(Toggle::ChNative, "Native TCP"), (Toggle::Https, "TLS")]
            }
            Engine::ClickHouse => &[
                (Toggle::ChNative, "Native TCP"),
                (Toggle::Https, "HTTPS"),
                (Toggle::ChSession, "Keep HTTP session"),
            ],
            Engine::Redis if self.toggles.redis_tls => &[
                (Toggle::RedisTls, "TLS"),
                (Toggle::RedisVerify, "Verify server certificate"),
            ],
            Engine::Redis => &[(Toggle::RedisTls, "TLS")],
            Engine::SqlServer if self.toggles.sql_strict => {
                return Some(hint(
                    "Strict requires TDS 8.0 and a verified server certificate.",
                ));
            }
            Engine::Cassandra if self.toggles.cql_bundle => {
                return Some(hint(
                    "The bundle supplies the hosts, client identity and trust root.",
                ));
            }
            Engine::SqlServer
                if self.toggles.aad_token
                    || self.toggles.passwordless_sql()
                    || self.toggles.azure_redirect =>
            {
                return Some(hint("This configuration requires verified TLS."));
            }
            Engine::SqlServer if self.toggles.always_encrypted => {
                return Some(hint("Always Encrypted requires verified TLS."));
            }
            Engine::SqlServer if self.toggles.sql_tls => &[
                (Toggle::SqlServerTls, "TLS"),
                (Toggle::SqlServerVerify, "Verify server certificate"),
            ],
            Engine::SqlServer => &[(Toggle::SqlServerTls, "TLS")],
            Engine::Cassandra if self.toggles.cassandra_tls => &[
                (Toggle::CassandraTls, "TLS"),
                (Toggle::CassandraVerify, "Verify server certificate"),
            ],
            Engine::Cassandra => &[(Toggle::CassandraTls, "TLS")],
        };
        let mut row = div().flex().flex_wrap().gap(px(crate::style::S7));
        for &(toggle, label) in switches {
            row = row.child(self.button(
                label,
                FormAction::EngineToggle(toggle),
                self.toggles.get(toggle),
                cx,
            ));
        }
        let warning = match self.engine {
            Engine::SqlServer if !self.toggles.sql_tls => {
                Some("Traffic and login credentials are unencrypted.")
            }
            Engine::SqlServer if !self.toggles.sql_verify => {
                Some("The server identity is not verified.")
            }
            Engine::Cassandra if self.toggles.cassandra_tls && !self.toggles.cassandra_verify => {
                Some("The server identity is not verified.")
            }
            Engine::Redis if self.toggles.redis_tls && !self.toggles.redis_verify => {
                Some("The server identity is not verified.")
            }
            _ => None,
        };
        Some(row.when_some(warning, |row, note| row.child(hint(note))))
    }

    /// One explicit unsaved probe through the backend's bounded dispatch ping.
    /// Results from an older form revision are discarded.
    pub(super) fn test_engine_connection(&mut self, cx: &mut Context<Self>) {
        let Kind::Connection { id } = &self.kind else {
            return;
        };
        let id = id.clone();
        let form = match self.engine_input(cx) {
            Ok(form) => form,
            Err(error) => {
                self.fail(error);
                cx.notify();
                return;
            }
        };
        let password = if self.shows_field("password") {
            self.value("password", cx)
        } else {
            String::new()
        };
        let secondary = self.secondary_password(cx);
        let Some(state) = self.diagnosis.as_mut() else {
            return;
        };
        state.invalidate();
        let revision = state.revision();
        let backend = self.host.backend.clone();
        let work = self.host.runtime.spawn(async move {
            backend
                .test_engine_with_credentials(id, form, password, secondary)
                .await
        });
        self.busy = true;
        self.note("Testing connection…");
        for field in &self.fields {
            field
                .editor
                .update(cx, |editor, _| editor.set_read_only(true));
        }
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = work
                .await
                .unwrap_or_else(|_| Err("Connection test could not finish".into()));
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                for field in &this.fields {
                    field
                        .editor
                        .update(cx, |editor, _| editor.set_read_only(false));
                }
                let current = this
                    .diagnosis
                    .as_ref()
                    .is_some_and(|state| state.revision() == revision);
                if !current {
                    this.note("Connection settings changed; test again");
                } else {
                    let reachable =
                        matches!(result, Ok(DevelopmentConnectionTest::Reachable { .. }));
                    let text = test_message(result);
                    if reachable {
                        this.say(text, Tone::Success);
                    } else {
                        this.fail(text);
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn test_message(result: Result<DevelopmentConnectionTest, String>) -> String {
    match result {
        Ok(DevelopmentConnectionTest::Reachable { latency_ms }) => {
            format!("Connected in {latency_ms} ms")
        }
        Ok(DevelopmentConnectionTest::Failed { reason }) => format!(
            "Connection test failed: {}",
            match reason {
                DevelopmentConnectionFailure::ConnectionLost => "server unreachable".to_owned(),
                DevelopmentConnectionFailure::Timeout => "timed out".to_owned(),
                DevelopmentConnectionFailure::Authentication =>
                    "authentication rejected".to_owned(),
                DevelopmentConnectionFailure::Database =>
                    "server refused the connection".to_owned(),
                DevelopmentConnectionFailure::Tls(kind) => format!("TLS ({kind:?})"),
                DevelopmentConnectionFailure::SshTunnel => "SSH route failed".to_owned(),
                DevelopmentConnectionFailure::SshHostKey => {
                    "SSH host key needs review under Bastion servers".to_owned()
                }
            }
        ),
        Err(error) => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_results_are_redacted_classes_or_local_validation_text() {
        assert_eq!(
            test_message(Ok(DevelopmentConnectionTest::Reachable { latency_ms: 7 })),
            "Connected in 7 ms"
        );
        assert_eq!(
            test_message(Ok(DevelopmentConnectionTest::Failed {
                reason: DevelopmentConnectionFailure::Authentication
            })),
            "Connection test failed: authentication rejected"
        );
        assert_eq!(
            test_message(Err("SQLite database file does not exist".into())),
            "SQLite database file does not exist"
        );
    }
}
