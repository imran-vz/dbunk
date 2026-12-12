//! Structure actions produce an editable query. Generating the draft never
//! submits it, even when the connection allows unconfirmed DDL.
use super::*;
use crate::bounded_field::Field;
use dbunk_lib::backend::remote::schema::{self, Change};

pub(super) struct Ddl {
    change: Change,
    name: Entity<Field>,
    value: Entity<Field>,
}

fn labels(change: Change) -> (&'static str, Option<&'static str>) {
    match change {
        Change::AddColumn => ("Column name", Some("Data type")),
        Change::DropColumn => ("Column to drop", None),
        Change::RenameColumn => ("Current column", Some("New name")),
        Change::RenameTable => ("New table name", None),
        Change::CreateIndex => ("Index name", Some("Column")),
        Change::DropIndex => ("Index to drop", None),
    }
}

impl ClickHouseDocument {
    pub(super) fn schema_bar(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        if !matches!(
            self.mode,
            Mode::Structure {
                kind: ObjectKind::Table,
                ..
            }
        ) || self.structure.is_none()
        {
            return None;
        }
        let Some(TabularSession::Remote(session)) =
            self.sessions.read(cx).session(&self.connection)
        else {
            return None;
        };
        if session.read_only() {
            return None;
        }
        let mut root = div().flex().flex_col().flex_none().bg(style::panel());
        let mut choices = div().flex().flex_wrap().gap(px(style::S2)).p(px(style::S2));
        for (label, change) in [
            ("Add column", Change::AddColumn),
            ("Rename column", Change::RenameColumn),
            ("Drop column", Change::DropColumn),
            ("Create index", Change::CreateIndex),
            ("Drop index", Change::DropIndex),
            ("Rename table", Change::RenameTable),
        ] {
            if change == Change::RenameTable && self.engine != "SQL Server" {
                continue;
            }
            choices = choices.child(
                ui::tool_button(
                    label,
                    label,
                    None,
                    self.run.is_none(),
                    self.ddl.as_ref().is_some_and(|d| d.change == change),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.run.is_some() {
                        return;
                    }
                    let (first, second) = labels(change);
                    let mut field =
                        |key| cx.new(|cx| Field::new(key, 1024, false, String::new(), window, cx));
                    let name = field(first);
                    let value = field(second.unwrap_or("Value"));
                    window.focus(&name.focus_handle(cx), cx);
                    this.ddl = Some(Ddl {
                        change,
                        name,
                        value,
                    });
                    this.status = if this.engine == "Cassandra" && change == Change::RenameColumn {
                        "Only Cassandra primary key columns can be renamed."
                    } else {
                        "Open the generated statement in a query tab to review it."
                    }
                    .into();
                    this.error = None;
                    cx.notify();
                })),
            );
        }
        root = root.child(choices);
        if let Some(draft) = &self.ddl {
            let (first, second) = labels(draft.change);
            let input = |label: &'static str, field: &Entity<Field>| {
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .child(label)
                    .child(ui::field().child(field.clone()))
            };
            root = root.child(
                div()
                    .flex()
                    .items_end()
                    .flex_wrap()
                    .gap(px(style::S3))
                    .p(px(style::S3))
                    .child(input(first, &draft.name))
                    .when_some(second, |bar, label| bar.child(input(label, &draft.value)))
                    .child(
                        ui::button("dismiss-ddl", "Cancel", ui::Variant::Ghost, true).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.ddl = None;
                                this.error = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        ui::tool_button_accent(
                            "show-ddl",
                            "Review in query",
                            None,
                            self.run.is_none(),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.generate_ddl(window, cx))),
                    ),
            );
        }
        Some(root)
    }

    fn generate_ddl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.ddl.as_ref() else {
            return;
        };
        let Some((namespace, table, _)) = self.mode.object() else {
            return;
        };
        for field in [&draft.name, &draft.value] {
            if field.update(cx, |f, cx| f.composing(window, cx)) {
                return;
            }
        }
        let statement = (|| {
            let name = draft.name.read(cx).value(cx)?;
            let value = draft.value.read(cx).value(cx)?;
            schema::statement(self.engine, namespace, table, draft.change, &name, &value)
        })();
        match statement {
            Ok(sql) => {
                self.error = None;
                cx.emit(DocumentEvent::Draft(sql));
            }
            Err(error) => {
                self.error = Some(error);
                self.error_seq += 1;
            }
        }
        cx.notify();
    }
    pub fn set_ddl(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((editor, _)) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_text(sql, window, cx));
            self.status="Review the statement, then select it and run. Refresh the structure after applying.".into();
            cx.notify();
        }
    }
}
