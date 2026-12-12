//! One-run SQL Server input. Only SQL with placeholders reaches the normal
//! query editor, result provenance or drafts. Drop the entire editor (including
//! undo state) at the end of the request. Review keeps this same field locked.
use super::*;
use crate::accessible_editor::fresh_editor;
use dbunk_lib::backend::remote::{EncryptedParameter, validate_encrypted_parameters};
use editor::{EditorEvent, EditorMode};
use gpui::EntityInputHandler;

const MAX_BYTES: usize = 1024 * 1024;
const JSON_HINT: &str = r#"[{"sqlType":"int","value":"42"},{"sqlType":"nvarchar","value":null}]"#;
const BAD_JSON: &str =
    "Use a JSON array with sqlType and value for each placeholder. Values must be strings or null.";
const TYPES: &str = "Match each encrypted column type. Include precision and scale, such as decimal(12,2) or datetime2(7).";

fn parse(sql: &str, json: &str) -> Result<Vec<EncryptedParameter>, String> {
    if json.len() > MAX_BYTES {
        return Err("Encrypted parameters exceed 1 MiB".into());
    }
    // Serde errors can include pasted keys or values. Never show them.
    let mut parameters: Vec<EncryptedParameter> =
        serde_json::from_str(json).map_err(|_| BAD_JSON)?;
    for parameter in &mut parameters {
        parameter.sql_type.make_ascii_lowercase();
    }
    validate_encrypted_parameters(sql, &parameters)?;
    Ok(parameters)
}

pub(super) struct Input {
    session: TabularSession,
    editor: Entity<Editor>,
    accessible: Entity<AccessibleEditor>,
    _changes: Subscription,
    edit_bytes: usize,
}

impl Input {
    pub(super) fn belongs_to(&self, session: &TabularSession) -> bool {
        session.same(&self.session) && session.always_encrypted()
    }

    pub(super) fn composing(
        &self,
        window: &mut Window,
        cx: &mut Context<ClickHouseDocument>,
    ) -> bool {
        self.editor.update(cx, |editor, cx| {
            editor.marked_text_range(window, cx).is_some()
        })
    }

    pub(super) fn lock(
        &self,
        session: &TabularSession,
        sql: &str,
        cx: &mut Context<ClickHouseDocument>,
    ) -> Result<Vec<EncryptedParameter>, String> {
        if !self.belongs_to(session) {
            return Err("Session changed. Enter the encrypted parameters again.".into());
        }
        if self.editor.read(cx).buffer().read(cx).len(cx).0 > MAX_BYTES {
            return Err("Encrypted parameters exceed 1 MiB".into());
        }
        let parameters = parse(sql, &self.editor.read(cx).text(cx))?;
        self.editor
            .update(cx, |editor, _| editor.set_read_only(true));
        Ok(parameters)
    }

    pub(super) fn view(&self) -> gpui::Div {
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(style::S2))
            .px(px(style::INSET_BAR))
            .py(px(style::S3))
            .border_b_1()
            .border_color(style::line_soft())
            .bg(style::panel())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(style::S3))
                    .text_size(px(style::FONT_SMALL))
                    .text_color(style::dim())
                    .child("JSON array, one object per ?")
                    .child(div().text_color(style::warn()).child(
                        "Values are visible on screen. Cleared after run or close. Never saved.",
                    )),
            )
            .child(
                ui::field()
                    .font_family(style::MONO)
                    .text_size(px(style::FONT_DATA))
                    .child(self.accessible.clone()),
            )
    }
}

impl ClickHouseDocument {
    pub(super) fn toggle_encrypted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Query || self.run.is_some() {
            return;
        }
        self.confirmation = None;
        if self.encrypted.take().is_some() {
            self.status = "Encrypted parameters cleared".into();
            self.focus_document(window, cx);
            cx.notify();
            return;
        }
        let Some(session) = self.session(cx).filter(TabularSession::always_encrypted) else {
            return;
        };
        self.error = None;
        self.install_input(session, String::new(), window, cx);
        self.status = TYPES.into();
        cx.notify();
    }

    fn install_input(
        &mut self,
        session: TabularSession,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = cx.new(|cx| {
            let mut field = fresh_editor(
                text,
                EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: Some(3),
                },
                window,
                cx,
            );
            field.set_should_serialize(false, cx);
            field.set_use_selection_highlight(false);
            field.set_placeholder_text(JSON_HINT, window, cx);
            field
        });
        // Text is visible for editing the JSON. Use the secure wrapper to
        // keep values out of accessibility snapshots and clipboard actions.
        let accessible = cx.new(|cx| {
            AccessibleEditor::field(editor.clone(), "Encrypted parameters JSON", true, cx)
        });
        let changes = cx.subscribe_in(&editor, window, |this, editor, event, window, cx| {
            if !matches!(
                event,
                EditorEvent::BufferEdited | EditorEvent::InputHandled { .. } | EditorEvent::Blurred
            ) {
                return;
            }
            let Some(input) = this.encrypted.as_mut().filter(|p| &p.editor == editor) else {
                return;
            };
            let bytes = editor.read(cx).buffer().read(cx).len(cx).0;
            if matches!(event, EditorEvent::BufferEdited) {
                input.edit_bytes = input.edit_bytes.saturating_add(bytes).saturating_add(256);
            }
            if bytes <= MAX_BYTES
                && (input.edit_bytes <= 8 * MAX_BYTES || input.composing(window, cx))
            {
                return;
            }
            // Release deleted text as well as undo entries. Defer replacing
            // this subscription until the current notification has returned.
            let editor = editor.clone();
            cx.defer_in(window, move |this, window, cx| {
                let Some(input) = this.encrypted.as_ref().filter(|p| p.editor == editor) else {
                    return;
                };
                if this.run.is_some() || this.confirmation.is_some() {
                    return;
                }
                let session = input.session.clone();
                let oversize = editor.read(cx).buffer().read(cx).len(cx).0 > MAX_BYTES;
                if oversize {
                    // Keep encrypted mode active. Run must never fall back to
                    // an ordinary query after an oversized paste.
                    this.install_input(session, String::new(), window, cx);
                    this.status = "Encrypted input cleared because it exceeded 1 MiB".into();
                } else if !input.composing(window, cx) {
                    let value = editor.read(cx).text(cx);
                    let selected = editor.update(cx, |e, cx| {
                        e.selections
                            .newest::<MultiBufferOffset>(&e.display_snapshot(cx))
                    });
                    let (anchor, head) = if selected.reversed {
                        (selected.end, selected.start)
                    } else {
                        (selected.start, selected.end)
                    };
                    this.install_input(session, value, window, cx);
                    if let Some(input) = &this.encrypted {
                        input.editor.update(cx, |editor, cx| {
                            editor.change_selections(
                                editor::SelectionEffects::no_scroll(),
                                window,
                                cx,
                                |s| s.select_ranges([anchor..head]),
                            );
                        });
                    }
                }
                cx.notify();
            });
        });
        if self
            .encrypted
            .as_ref()
            .is_none_or(|old| old.editor.focus_handle(cx).is_focused(window))
        {
            window.focus(&editor.focus_handle(cx), cx);
        }
        self.encrypted = Some(Input {
            session,
            editor,
            accessible,
            _changes: changes,
            edit_bytes: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQL: &str = "SELECT id FROM dbo.accounts WHERE name = ? AND status = ?";

    #[test]
    fn values_stay_typed_ordered_and_distinct_from_sql_null() {
        let params = parse(
            SQL,
            r#"[{"sqlType":"NVARCHAR","value":""},{"sqlType":"varchar","value":null}]"#,
        )
        .unwrap();
        assert_eq!(params[0].sql_type, "nvarchar");
        assert_eq!(params[0].value.as_deref(), Some(""));
        assert!(params[1].value.is_none());
        let json = r#"[{"sqlType":"nvarchar","value":"O'Reilly ?;\n雪"},
            {"sqlType":"bigint","value":"9223372036854775807"}]"#;
        let params = parse(SQL, json).unwrap();
        assert_eq!(params[0].value.as_deref(), Some("O'Reilly ?;\n雪"));
        assert_eq!(params[1].value.as_deref(), Some("9223372036854775807"));
    }

    #[test]
    fn invalid_or_ambiguous_inputs_never_echo_secrets() {
        for json in [
            "[]",
            r#"[{"sqlType":"nvarchar"}]"#,
            r#"[{"sqlType":"nvarchar","value":"SECRET","value":"other"}]"#,
            r#"[{"sqlType":"nvarchar","value":"value","SECRET":true}]"#,
            r#"[{"sqlType":"int","value":null}]"#,
            r#"[{"sqlType":"int","value":42}]"#,
            r#"[{"sqlType":"SECRET","value":"SECRET"}]"#,
            r#"[{"sqlType":"nvarchar","value":"SECRET"}] SECRET"#,
        ] {
            let Err(message) = parse("SELECT id FROM dbo.accounts WHERE id = ?", json) else {
                panic!("accepted invalid encrypted input")
            };
            assert!(!message.contains("SECRET"));
        }
        assert!(parse("SELECT ?; DELETE FROM t WHERE x = ?", JSON_HINT).is_err());
        assert!(parse("SELECT '?' AS marker WHERE id = ?", JSON_HINT).is_err());
        assert!(parse("SELECT ? AS k WHERE id = ? -- ?", JSON_HINT).is_ok());
        let oversized = format!(
            "[{}]",
            vec![r#"{"sqlType":"bit","value":"1"}"#; 257].join(",")
        );
        assert!(parse(SQL, &oversized).is_err());
        assert!(parse(SQL, &" ".repeat(MAX_BYTES + 1)).is_err());
    }
}
