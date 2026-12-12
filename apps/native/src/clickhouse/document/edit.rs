//! Remote editors keep one draft on the loaded page. No cell write is sent
//! until the user has reviewed the exact, server-specific statement.
use super::*;
use crate::{
    bounded_field::Field,
    data_model::{CellRef, DraftOverlay, EditSeed, OverlayValue, RowMark},
    grid::InlineEditorSlot,
};
use dbunk_lib::backend::remote::{CellChange, CellReview};
use uuid::Uuid;

pub(super) struct CellEditor {
    row: usize,
    column: usize,
    input: Entity<Field>,
    null: bool,
    review: Option<CellReview>,
}

impl ClickHouseDocument {
    pub(super) fn edit_cell(
        &mut self,
        row: usize,
        column: usize,
        seed: &EditSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.is_some() || self.run.is_some() {
            return;
        }
        let Some(TabularSession::Remote(remote)) = self.session(cx) else {
            return;
        };
        let Some(page) = self.page_data.as_ref() else {
            return;
        };
        let Some(value) = page.rows.get(row).and_then(|cells| cells.get(column)) else {
            return;
        };
        if remote.read_only()
            || !matches!(
                self.mode,
                Mode::Data {
                    kind: ObjectKind::Table,
                    ..
                }
            )
        {
            self.status = "This table is read-only".into();
            cx.notify();
            return;
        }
        if self.page_epoch.is_none() || remote.data_epoch() != self.page_epoch {
            self.status = "Reload the page before editing".into();
            cx.notify();
            return;
        }
        let text = match seed {
            EditSeed::Replace(text) => text.clone(),
            EditSeed::Clear => String::new(),
            EditSeed::Keep => value.clone().unwrap_or_default(),
        };
        if text.len() > 65536 || text.contains(['\r', '\n']) {
            self.status = "Use a statement to edit multiline or large values".into();
            cx.notify();
            return;
        }
        let input = cx.new(|cx| Field::new("Cell value", 65536, false, text, window, cx));
        self.grid.update(cx, |grid, cx| {
            grid.set_inline_editor(
                Some(InlineEditorSlot {
                    cell: CellRef::Page(row),
                    source: column,
                    view: input.clone().into(),
                }),
                cx,
            )
        });
        window.focus(&input.focus_handle(cx), cx);
        self.edit = Some(CellEditor {
            row,
            column,
            input,
            null: false,
            review: None,
        });
        self.error = None;
        self.status = format!("Editing {}", page.columns[column].name);
        cx.notify();
    }

    pub(super) fn discard_edit(&mut self, cx: &mut Context<Self>) {
        if self.edit.take().is_some() {
            let count = self.rows.unwrap_or_default();
            self.grid.update(cx, |grid, cx| {
                grid.set_inline_editor(None, cx);
                grid.set_overlay(Rc::new(DraftOverlay::empty(count)), cx);
            });
            cx.notify();
        }
    }

    fn edit_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        self.error_seq += 1;
        self.status = "Edit was not confirmed".into();
        cx.notify();
    }

    fn review_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        let Some(session @ TabularSession::Remote(_)) = self.session(cx) else {
            return;
        };
        let (Some(edit), Some(page), Some(epoch), Some((database, table, _))) = (
            &self.edit,
            &self.page_data,
            self.page_epoch,
            self.mode.object(),
        ) else {
            return;
        };
        if edit
            .input
            .update(cx, |input, cx| input.composing(window, cx))
        {
            return;
        }
        let text = match edit.input.read(cx).value(cx) {
            Ok(text) => text,
            Err(error) => return self.edit_error(error.into(), cx),
        };
        let value = (!edit.null).then_some(text);
        let row = edit.row;
        let column = edit.column;
        let change = CellChange {
            database: database.into(),
            table: table.into(),
            epoch,
            columns: page.columns.iter().map(|c| c.name.clone()).collect(),
            row: page.rows[row].clone(),
            index: column,
            value: value.clone(),
        };
        edit.input
            .update(cx, |field, cx| field.set_readonly(true, cx));
        self.status = "Checking the original row…".into();
        self.error = None;
        let TabularSession::Remote(client) = session.clone() else {
            unreachable!()
        };
        let work = self
            .host
            .runtime
            .spawn(async move { client.review_cell(change).await });
        let abort = work.abort_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err("Review stopped".into()));
            this.update(cx, |this, cx| {
                this.run = None;
                let Some(edit) = this.edit.as_mut() else {
                    return;
                };
                match result {
                    Ok(review) => {
                        edit.review = Some(review);
                        this.status = "Review the update before applying".into();
                        let mut overlay = DraftOverlay::empty(this.rows.unwrap_or_default());
                        let truncated = value.as_ref().is_some_and(|text| text.len() > 2048);
                        let text =
                            value.map(|text| text[..text.floor_char_boundary(2048)].to_owned());
                        overlay.rows[row] = Some(RowMark::Updated {
                            change: Uuid::new_v4(),
                            included: true,
                            cells: vec![(column, OverlayValue { text, truncated })],
                        });
                        this.grid.update(cx, |grid, cx| {
                            grid.set_inline_editor(None, cx);
                            grid.set_overlay(Rc::new(overlay), cx);
                        });
                    }
                    Err(error) => {
                        edit.input
                            .update(cx, |field, cx| field.set_readonly(edit.null, cx));
                        this.edit_error(error, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.run = Some(Run {
            session,
            abort,
            query_id: Uuid::new_v4().to_string(),
            _task: task,
        });
        cx.notify();
    }

    fn apply_cell(&mut self, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        let Some(session @ TabularSession::Remote(_)) = self.session(cx) else {
            return;
        };
        let Some(review) = self.edit.as_mut().and_then(|edit| edit.review.take()) else {
            return;
        };
        self.discard_edit(cx);
        self.status = "Applying update…".into();
        let TabularSession::Remote(client) = session.clone() else {
            unreachable!()
        };
        let query_id = Uuid::new_v4().to_string();
        let id = query_id.clone();
        let work = self
            .host
            .runtime
            .spawn(async move { client.apply_cell(review, &id).await });
        let abort = work.abort_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| {
                Err("Update interrupted. Check the outcome before retrying.".into())
            });
            this.update(cx, |this, cx| {
                this.run = None;
                this.page_epoch = None;
                match result {
                    Ok(()) => {
                        if this.engine == "Cassandra" {
                            this.paging = Paging::default();
                        }
                        this.load(cx);
                    }
                    Err(error) => this.edit_error(error, cx),
                }
                cx.notify();
            })
            .ok();
        });
        self.run = Some(Run {
            session,
            abort,
            query_id,
            _task: task,
        });
        cx.notify();
    }

    pub(super) fn edit_panel(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let edit = self.edit.as_ref()?;
        let idle = self.run.is_none();
        let mut bar = ui::toolbar();
        if edit.review.is_none() {
            bar = bar.child(
                ui::tool_button("remote-null", "NULL", None, idle, edit.null).on_click(
                    cx.listener(|this, _, _, cx| {
                        if this.run.is_none()
                            && let Some(edit) = this.edit.as_mut()
                        {
                            edit.null = !edit.null;
                            edit.input
                                .update(cx, |field, cx| field.set_readonly(edit.null, cx));
                            cx.notify();
                        }
                    }),
                ),
            );
        }
        bar = bar.child(ui::grow()).child(
            ui::button("remote-discard", "Discard", ui::Variant::Ghost, idle).on_click(
                cx.listener(|this, _, _, cx| {
                    if this.run.is_none() {
                        this.discard_edit(cx);
                        this.status = "Edit discarded".into();
                        this.error = None;
                    }
                }),
            ),
        );
        bar = if edit.review.is_some() {
            bar.child(
                ui::tool_button_accent("remote-apply", "Apply change", None, idle)
                    .on_click(cx.listener(|this, _, _, cx| this.apply_cell(cx))),
            )
        } else {
            bar.child(
                ui::tool_button_accent("remote-review", "Review SQL", None, idle)
                    .on_click(cx.listener(|this, _, window, cx| this.review_cell(window, cx))),
            )
        };
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .bg(style::panel())
                .when_some(edit.review.as_ref(), |panel, review| {
                    panel.child(
                        div()
                            .id("remote-update-source")
                            .max_h(px(160.))
                            .overflow_scroll()
                            .p(px(style::S4))
                            .font_family(style::MONO)
                            .text_size(px(style::FONT_DATA))
                            .child(review.sql.clone()),
                    )
                })
                .child(bar),
        )
    }
}
