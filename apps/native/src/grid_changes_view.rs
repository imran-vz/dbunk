//! Single owner for the current page and its draft. Review tokens stay inside
//! the driver that minted them. A session switch drops the entire binding.
use crate::{
    bounded_field::Field,
    controller::Host,
    data_model::{CellRef, DraftOverlay, EditSeed, OverlayValue, RowMark},
    export_view::PinnedTable,
    grid::{GridEvent, InlineEditorSlot, ResultGrid, TableEditing},
    style, ui,
};
use dbunk_lib::backend::{
    delimited,
    grid_changes::{Action as RowsAction, Change},
    result_files::Cancellation,
};
use gpui::{
    Context, Entity, EventEmitter, Focusable, Subscription, Task, Window, div, prelude::*, px,
};
use std::{rc::Rc, sync::Arc};
use uuid::Uuid;

mod file_import;
pub(crate) use dbunk_lib::backend::grid_changes::Driver;
use file_import::{Approval, StopImport};

pub(crate) struct Reload;
pub(crate) struct GridChanges {
    grid: Entity<ResultGrid>,
    host: Arc<Host>,
    namespace: String,
    table: String,
    columns: Vec<String>,
    session: Option<Driver>,
    edit: Option<CellEditor>,
    run: Option<Task<()>>,
    importing: Option<StopImport>,
    status: String,
    error: Option<String>,
    _events: Subscription,
}
impl EventEmitter<Reload> for GridChanges {}
impl GridChanges {
    pub fn new(
        host: Arc<Host>,
        grid: Entity<ResultGrid>,
        namespace: String,
        table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let events = cx.subscribe_in(&grid, window, |this, _, event: &GridEvent, window, cx| {
            if this.session.is_none() {
                return;
            }
            match event {
                GridEvent::EditCell {
                    cell: CellRef::Page(row),
                    source,
                    seed,
                } => this.edit_cell(*row, *source, seed, window, cx),
                GridEvent::CheckedRowsChanged | GridEvent::ExportVisibilityChanged => cx.notify(),
                GridEvent::Status(status) => {
                    this.status = status.to_string();
                    cx.notify();
                }
                _ => {}
            }
        });
        Self {
            host,
            grid,
            namespace,
            table,
            columns: vec![],
            session: None,
            edit: None,
            run: None,
            importing: None,
            status: String::new(),
            error: None,
            _events: events,
        }
    }
    pub fn busy(&self) -> bool {
        self.run.is_some() || self.edit.is_some()
    }
    pub fn detach(&mut self, cx: &mut Context<Self>) {
        self.run = None;
        self.importing = None;
        self.discard_edit(cx);
        self.session = None;
        self.columns.clear();
        self.error = None;
        self.status.clear();
        self.grid.update(cx, |grid, cx| grid.end_table_editing(cx));
        cx.notify();
    }
    pub fn bind(
        &mut self,
        driver: Driver,
        columns: Vec<String>,
        rows: usize,
        cx: &mut Context<Self>,
    ) {
        self.detach(cx);
        if !driver.current() || self.grid.read(cx).row_count() != rows || columns.is_empty() {
            return;
        }
        self.session = Some(driver);
        self.columns = columns;
        self.grid.update(cx, |grid, cx| {
            grid.set_table_editing(
                TableEditing {
                    editable: true,
                    checkboxes: true,
                    reason: None,
                },
                cx,
            )
        });
        cx.notify();
    }
}
impl Render for GridChanges {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .flex_col()
            .when(self.importing.is_some(), |root| {
                root.child(
                    ui::tool_button("stop-file-import", "Stop import", None, true, false).on_click(
                        cx.listener(|this, _, _, cx| {
                            if let Some(token) = &this.importing {
                                token.0.cancel();
                                this.status = "Stopping import…".into();
                                cx.notify();
                            }
                        }),
                    ),
                )
            })
            .children(self.batch_bar(cx))
            .children(self.edit_panel(cx))
            .when_some(self.error.clone(), |root, error| {
                root.child(ui::error_banner("grid-write-error", error))
            })
            .when(!self.status.is_empty(), |root| {
                root.child(ui::status_line().child(self.status.clone()))
            })
    }
}
struct CellEditor {
    kind: Edit,
    selected: Vec<usize>,
    tab: bool,
    input: Entity<Field>,
    range: Option<Entity<Field>>,
    loading: Option<Cancellation>,
    null: bool,
    review: Option<(Approval, gpui::SharedString)>,
}

impl Drop for CellEditor {
    fn drop(&mut self) {
        if let Some(token) = self.loading.take() {
            token.cancel();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit {
    Cell(usize),
    Insert,
    Update,
    Delete,
}

impl CellEditor {
    fn action(
        &self,
        text: String,
        columns: &[String],
    ) -> Result<(RowsAction, Option<dbunk_lib::backend::dataset::Dataset>), String> {
        match self.kind {
            Edit::Cell(column) => Ok((
                RowsAction::Update {
                    values: vec![(column, (!self.null).then_some(text))],
                },
                None,
            )),
            Edit::Delete => Ok((RowsAction::Delete, None)),
            Edit::Insert => Ok((
                RowsAction::Insert,
                Some(delimited::parse(text.as_bytes(), self.tab)?),
            )),
            Edit::Update => {
                let mut data = delimited::parse(text.as_bytes(), self.tab)?;
                if data.rows.len() != 1 {
                    return Err("Enter one row of replacement values below the column names".into());
                }
                let mut values = Vec::new();
                for (name, value) in data.columns.into_iter().zip(data.rows.remove(0)) {
                    let index = columns
                        .iter()
                        .position(|c| c == &name)
                        .ok_or_else(|| format!("Unknown column {name}"))?;
                    values.push((index, value));
                }
                Ok((RowsAction::Update { values }, None))
            }
        }
    }
}
impl GridChanges {
    fn batch_bar(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        if self.edit.is_some() || self.session.is_none() || self.grid.read(cx).export_visible() {
            return None;
        }
        let checked = self.grid.read(cx).checked_rows().len();
        let ready = self.run.is_none();
        let mut bar = ui::toolbar();
        for (key, label, kind) in [
            ("add-rows", "Add rows".to_owned(), Edit::Insert),
            ("update-rows", format!("Update {checked}"), Edit::Update),
            ("delete-rows", format!("Delete {checked}"), Edit::Delete),
        ] {
            bar = bar.child(
                ui::tool_button(
                    key,
                    label,
                    None,
                    ready && (checked > 0 || kind == Edit::Insert),
                    false,
                )
                .on_click(
                    cx.listener(move |this, _, window, cx| this.start_batch(kind, window, cx)),
                ),
            );
        }
        Some(
            bar.child(ui::grow()).child(
                ui::tool_button(
                    "grid-export",
                    "Export",
                    None,
                    ready && self.grid.read(cx).can_export(),
                    false,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.grid
                        .update(cx, |grid, cx| grid.open_export(window, cx))
                })),
            ),
        )
    }

    fn start_batch(&mut self, kind: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() || self.edit.is_some() || self.grid.read(cx).export_visible() {
            return;
        }
        if !self.session.as_ref().is_some_and(Driver::current) {
            return self.edit_error("Reload the page before editing".into(), cx);
        }
        let selected = if kind == Edit::Insert {
            vec![]
        } else {
            self.grid.read(cx).checked_rows()
        };
        if kind != Edit::Insert && selected.is_empty() {
            return;
        }
        let text = if kind == Edit::Insert {
            let headers = self
                .columns
                .iter()
                .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(",");
            format!("{headers}\n")
        } else {
            String::new()
        };
        if text.len() > delimited::MAX_BYTES {
            return self.edit_error(
                "The column list is too large. Use the query editor".into(),
                cx,
            );
        }
        let input = cx.new(|cx| {
            Field::new(
                "Rows with column names",
                delimited::MAX_BYTES,
                true,
                text,
                window,
                cx,
            )
        });
        self.status = match kind {
            Edit::Insert => {
                "Omit generated columns. Include the primary key unless the server assigns it."
                    .into()
            }
            Edit::Update => format!(
                "Enter column names and one replacement row for {} checked rows",
                selected.len()
            ),
            _ => format!("Review deletion of {} complete rows", selected.len()),
        };
        self.error = None;
        if kind != Edit::Delete {
            window.focus(&input.focus_handle(cx), cx);
        }
        self.edit = Some(CellEditor {
            kind,
            selected,
            range: (kind == Edit::Insert).then(|| {
                cx.new(|cx| {
                    Field::new(
                        "File data rows, such as 1-500. Blank means all",
                        32,
                        false,
                        String::new(),
                        window,
                        cx,
                    )
                })
            }),
            loading: None,
            tab: false,
            input,
            null: false,
            review: None,
        });
        if kind == Edit::Delete {
            self.review_cell(window, cx);
        }
        cx.notify();
    }

    fn edit_cell(
        &mut self,
        row: usize,
        column: usize,
        seed: &EditSeed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.edit.is_some() || self.run.is_some() || self.grid.read(cx).export_visible() {
            return;
        }
        if !self.session.as_ref().is_some_and(Driver::current) {
            return self.edit_error("Reload the page before editing".into(), cx);
        }
        let Some(name) = self.columns.get(column) else {
            return self.edit_error("The column list changed. Refresh before editing".into(), cx);
        };
        let Some(value) = self.grid.read(cx).row(row).and_then(|r| r.get(column)) else {
            return;
        };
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
            kind: Edit::Cell(column),
            selected: vec![row],
            range: None,
            loading: None,
            tab: false,
            input,
            null: false,
            review: None,
        });
        self.error = None;
        self.status = format!("Editing {name}");
        cx.notify();
    }

    fn discard_edit(&mut self, cx: &mut Context<Self>) {
        if self.edit.take().is_some() {
            let count = self.grid.read(cx).row_count();
            self.grid.update(cx, |grid, cx| {
                grid.set_inline_editor(None, cx);
                grid.set_overlay(Rc::new(DraftOverlay::empty(count)), cx);
            });
            cx.notify();
        }
    }

    fn edit_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);

        self.status = "Edit was not confirmed".into();
        cx.notify();
    }

    fn review_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        let Some(edit) = &self.edit else {
            return;
        };
        if edit.loading.is_some()
            || edit
                .input
                .update(cx, |input, cx| input.composing(window, cx))
        {
            return;
        }
        let text = match edit.input.read(cx).value(cx) {
            Ok(text) => text,
            Err(error) => return self.edit_error(error.into(), cx),
        };
        let (action, insert) = match edit.action(text, &self.columns) {
            Ok(plan) => plan,
            Err(error) => return self.edit_error(error, cx),
        };
        self.review_action(action, insert, None, cx);
    }

    fn review_action(
        &mut self,
        action: RowsAction,
        insert: Option<dbunk_lib::backend::dataset::Dataset>,
        source: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let (Some(session), Some(edit)) = (self.session.clone(), &self.edit) else {
            return;
        };
        let mut columns = self.columns.clone();
        let selected = edit.selected.clone();
        if let RowsAction::Update { values } = &action {
            let row_bytes = values.iter().fold(0usize, |n, (_, v)| {
                n.saturating_add(v.as_ref().map_or(0, String::len) + 64)
            });
            if row_bytes.saturating_mul(selected.len()) > delimited::MAX_BYTES {
                return self.edit_error(
                    "The combined updates exceed 1 MiB. Select fewer rows or columns.".into(),
                    cx,
                );
            }
        }
        let rows = if let Some(data) = insert {
            columns = data.columns;
            data.rows
        } else {
            let Some(rows) = selected
                .iter()
                .map(|&i| self.grid.read(cx).row(i).map(<[_]>::to_vec))
                .collect::<Option<Vec<_>>>()
            else {
                return self.edit_error("Selection changed. Reload the page".into(), cx);
            };
            rows
        };
        let mut overlay = DraftOverlay::empty(self.grid.read(cx).row_count());
        for (index, &row) in selected.iter().enumerate() {
            overlay.rows[row] = match &action {
                RowsAction::Update { .. } | RowsAction::UpdateEach { .. } => {
                    let Some(values) = action.values_for(index) else {
                        return self.edit_error("The selected rows changed".into(), cx);
                    };
                    let cells = values
                        .iter()
                        .filter(|(i, v)| {
                            self.grid.read(cx).row(row).and_then(|r| r.get(*i)) != Some(v)
                        })
                        .map(|(i, value)| {
                            let truncated = value.as_ref().is_some_and(|v| v.len() > 2048);
                            let text = value
                                .as_ref()
                                .map(|v| v[..v.floor_char_boundary(2048)].to_owned());
                            (*i, OverlayValue { text, truncated })
                        })
                        .collect();
                    Some(RowMark::Updated {
                        change: Uuid::new_v4(),
                        included: true,
                        cells,
                    })
                }
                RowsAction::Delete => Some(RowMark::Deleted {
                    change: Uuid::new_v4(),
                    included: true,
                }),
                RowsAction::Insert => None,
            };
        }
        let change = Change {
            namespace: self.namespace.clone(),
            table: self.table.clone(),
            columns,
            rows,
            action,
        };
        edit.input
            .update(cx, |field, cx| field.set_readonly(true, cx));
        self.status = "Checking changes…".into();
        self.error = None;
        let work = self
            .host
            .runtime
            .spawn(async move { session.review(change).await });
        let task = cx.spawn(async move |this, cx| {
            let result = work.await.unwrap_or_else(|_| Err("Review stopped".into()));
            this.update(cx, |this, cx| {
                this.run = None;
                let Some(edit) = this.edit.as_mut() else {
                    return;
                };
                match result {
                    Ok(review) => {
                        this.status = if review.count() == 1 {
                            "Review one change before applying".into()
                        } else if matches!(this.session, Some(Driver::ClickHouse(..)))
                            && edit.kind == Edit::Insert
                        {
                            format!(
                                "{} rows. Earlier batches stay committed if a later batch fails.",
                                review.count()
                            )
                        } else if matches!(&this.session, Some(Driver::Remote(session,_)) if session.engine_name()=="SQL Server") {
                            format!("Review {} changes in one transaction",review.count())
                        } else if review.partition_batch() {
                            format!("Review {} changes in one conditional batch", review.count())
                        } else if !matches!(this.session, Some(Driver::Remote(..))) {
                            format!("Review {} changes before applying", review.count())
                        } else {
                            format!(
                                "{} writes. Earlier writes stay committed if a later one fails.",
                                review.count()
                            )
                        };
                        if let Some(source) = source {
                            this.status = format!("{} · From {source}", this.status);
                        }
                        let sql = gpui::SharedString::from(review.sql().to_owned());
                        edit.review = Some((Approval::Rows(Box::new(review)), sql));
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
        self.run = Some(task);
        cx.notify();
    }

    fn apply_cell(&mut self, cx: &mut Context<Self>) {
        if self.run.is_some() || self.edit.as_ref().is_some_and(|e| e.loading.is_some()) {
            return;
        }
        let Some(session) = self.session.clone() else {
            return;
        };
        let Some((review, _)) = self.edit.as_mut().and_then(|edit| edit.review.take()) else {
            return;
        };
        self.discard_edit(cx);
        let mut progress = None;
        let work =
            match review {
                Approval::Rows(rows) => {
                    self.status = format!("Applying {} changes…", rows.count());
                    self.host
                        .runtime
                        .spawn(async move { session.apply(*rows).await })
                }
                Approval::File { review, .. } => {
                    let cancel = Cancellation::default();
                    self.status = format!(
                        "Importing {} rows in {} batches…",
                        review.rows(),
                        review.batches()
                    );
                    let (tx, rx) = tokio::sync::watch::channel(0usize);
                    progress = Some((review.rows(), rx));
                    let job = match self.host.files.start(
                        &self.host.runtime,
                        cancel.clone(),
                        move |token| review.apply_monitored(token, tx),
                    ) {
                        Ok(job) => job,
                        Err(e) => return self.edit_error(e.into(), cx),
                    };
                    self.importing = Some(StopImport(cancel));
                    self.host.runtime.spawn(async move {
                        let result = job.finish().await?;
                        Ok(dbunk_lib::backend::grid_changes::Outcome {
                            applied: result.applied,
                            total: result.total,
                            error: result.error.clone(),
                            uncertain: result.uncertain,
                        })
                    })
                }
            };
        let task = cx.spawn(async move |this, cx| {
            if let Some((total, mut rx)) = progress {
                while rx.changed().await.is_ok() {
                    let count = *rx.borrow_and_update();
                    if this
                        .update(cx, |this, cx| {
                            if this
                                .importing
                                .as_ref()
                                .is_some_and(|stop| !stop.0.is_cancelled())
                            {
                                this.status = format!("{count} of {total} rows processed");
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
            let result = work.await.unwrap_or_else(|_| {
                Err("Update interrupted. Check the outcome before retrying.".into())
            });
            this.update(cx, |this, cx| {
                this.run = None;
                this.importing = None;
                this.session = None;
                match result {
                    Ok(outcome) => {
                        this.grid.update(cx, |grid, cx| grid.clear_checked(cx));
                        if let Some(error) = outcome.error {
                            this.edit_error(error, cx);
                            this.status = format!(
                                "{} of {} writes confirmed. {}",
                                outcome.applied,
                                outcome.total,
                                if outcome.uncertain {
                                    "Check the server before retrying."
                                } else {
                                    "Refresh before continuing."
                                }
                            );
                            return;
                        }
                        this.status.clear();
                        cx.emit(Reload);
                    }
                    Err(error) => this.edit_error(error, cx),
                }
                cx.notify();
            })
            .ok();
        });
        self.run = Some(task);
        cx.notify();
    }

    fn load_rows(&mut self, pinned: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else { return };
        if self.run.is_some() || edit.review.is_some() || edit.loading.is_some() {
            return;
        }
        let input = edit.input.clone();
        let tab = edit.tab;
        if input.update(cx, |field, cx| field.composing(window, cx)) {
            return;
        }
        let selection = if let Some(field) = &edit.range
            && !pinned
        {
            if field.update(cx, |field, cx| field.composing(window, cx)) {
                return;
            }
            match field.read(cx).value(cx) {
                Ok(s) => s,
                Err(e) => return self.edit_error(e.into(), cx),
            }
        } else {
            String::new()
        };
        let source = if pinned {
            let source = self
                .host
                .pinned_result
                .lock()
                .unwrap()
                .as_ref()
                .map(|p| p.data.clone());
            if source.is_none() {
                return self.edit_error("Pin a result in Export first".into(), cx);
            }
            source
        } else {
            None
        };
        let picker = (!pinned).then(|| {
            cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            })
        });
        let token = Cancellation::default();
        edit.loading = Some(token.clone());
        input.update(cx, |field, cx| field.set_readonly(true, cx));
        if let Some(field) = &edit.range {
            field.update(cx, |field, cx| field.set_readonly(true, cx));
        }
        self.error = None;
        self.status = "Loading rows for review…".into();
        cx.notify();
        let host = self.host.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result: Result<_, String> = async {
                let path = if let Some(picker) = picker {
                    picker
                        .await
                        .map_err(|_| "Picker closed")?
                        .map_err(|_| "Could not open the file picker")?
                        .and_then(|paths| paths.into_iter().next())
                } else {
                    None
                };
                if token.is_cancelled() || (path.is_none() && !pinned) {
                    return Ok(None);
                }
                let job = host.files.start(&host.runtime, token, move |cancel| {
                    if let Some(data) = source {
                        Ok((
                            delimited::editable(&data, tab)?,
                            "Loaded pinned rows".to_owned(),
                        ))
                    } else {
                        let batch = delimited::read_range(
                            &path.ok_or("Choose a file")?,
                            tab,
                            &selection,
                            cancel,
                        )?;
                        Ok((
                            batch.text,
                            format!(
                                "Loaded data rows {} to {} of {}",
                                batch.first, batch.last, batch.total
                            ),
                        ))
                    }
                })?;
                Ok(Some(job.finish().await?))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                let Some(edit) = this.edit.as_mut().filter(|e| e.input == input) else {
                    return;
                };
                edit.loading = None;
                input.update(cx, |field, cx| field.set_readonly(false, cx));
                if let Some(field) = &edit.range {
                    field.update(cx, |field, cx| field.set_readonly(false, cx));
                }
                match result {
                    Ok(Some(loaded)) => {
                        let (text, summary) = loaded.as_ref();
                        if let Err(error) =
                            input.update(cx, |f, cx| f.set_value(text.clone(), window, cx))
                        {
                            return this.edit_error(error.into(), cx);
                        }
                        this.error = None;
                        this.status =
                            format!("{summary}. Check columns and values before applying.");
                    }
                    Ok(None) => this.status = "File selection cancelled".into(),
                    Err(error) => this.edit_error(error, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn edit_panel(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let edit = self.edit.as_ref()?;
        let idle = self.run.is_none() && edit.loading.is_none();
        let mut bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(style::S2))
            .p(px(style::S2));
        if edit.review.is_none() && matches!(edit.kind, Edit::Cell(_)) {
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
        let input = edit.review.is_none() && matches!(edit.kind, Edit::Insert | Edit::Update);
        if input {
            bar = bar
                .child(
                    ui::tool_button(
                        "bulk-delimiter",
                        if edit.tab { "TSV" } else { "CSV" },
                        None,
                        idle,
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(edit) = this.edit.as_mut()
                            && this.run.is_none()
                            && edit.loading.is_none()
                        {
                            edit.tab = !edit.tab;
                            cx.notify();
                        }
                    })),
                )
                .when_some(edit.range.clone(), |bar, range| {
                    bar.child("File rows")
                        .child(ui::field().w(px(114.)).child(range))
                        .child("1-500 or blank for all")
                })
                .child(
                    ui::tool_button("bulk-load", "Load to edit…", None, idle, false).on_click(
                        cx.listener(|this, _, window, cx| this.load_rows(false, window, cx)),
                    ),
                )
                .when(edit.kind == Edit::Update, |bar| {
                    bar.when_some(PinnedTable::changed_rows(&self.host),|bar,pin| {
                        bar.child(ui::tool_button("review-matches", "Review pinned changes", None, idle, false)
                            .on_click(cx.listener(move|this,_,window,cx|this.review_matches(pin.clone(),window,cx))))
                    })
                })
                .when(edit.kind == Edit::Insert, |bar| {
                    bar.child(
                        ui::tool_button("use-pinned", "Use pinned rows", None, idle, false)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load_rows(true, window, cx)),
                            ),
                    )
                })
                .when(edit.kind == Edit::Insert, |bar| {
                    bar.child(
                        ui::tool_button("review-file", "Review file…", None, idle, false).on_click(
                            cx.listener(|this, _, window, cx| this.review_file(false,window, cx)),
                        ),
                    )
                })
                .when(edit.kind==Edit::Insert,|bar| {
                    let pin=self.host.pinned_table.lock().unwrap().clone();
                    bar.when_some(pin,|bar,pin|bar.child(ui::tool_button("review-pin",format!("Review pinned table · {} rows",pin.snapshot.rows()),None,idle,false)
                        .on_click(cx.listener(move|this,_,window,cx|{
                            let same=this.host.pinned_table.lock().unwrap().as_ref().is_some_and(|p|Arc::ptr_eq(p,&pin));
                            if same{this.review_file(true,window,cx);}else{this.edit_error("The pinned table changed. Review the new source.".into(),cx);}
                        }))))
                })
                .child("CSV/TSV with header (\\N is NULL), JSON, JSONL, XML, Parquet, split ZIP or single-sheet XLSX");
        }
        bar = bar.child(ui::grow()).child(
            ui::button(
                "remote-discard",
                "Discard",
                ui::Variant::Ghost,
                self.run.is_none(),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                if this.run.is_none() {
                    this.discard_edit(cx);
                    this.status = "Edit discarded".into();
                    this.error = None;
                }
            })),
        );
        let from_file = if let Some((Approval::File { review, index }, _)) = &edit.review {
            let page = *index;
            bar = bar
                .child(
                    ui::tool_button("file-prev", "Previous", None, idle && page > 0, false)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.import_page(page.saturating_sub(1), cx)
                        })),
                )
                .child(format!("Batch {} of {}", page + 1, review.batches()))
                .child(
                    ui::tool_button(
                        "file-next",
                        "Next",
                        None,
                        idle && page + 1 < review.batches(),
                        false,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.import_page(page + 1, cx))),
                );
            Some(format!("Import {} rows", review.rows()))
        } else {
            None
        };
        bar = if edit.review.is_some() {
            bar.child(
                ui::tool_button_accent(
                    "remote-apply",
                    from_file.unwrap_or_else(|| {
                        if edit.kind == Edit::Delete {
                            "Apply deletion".to_owned()
                        } else {
                            "Apply changes".to_owned()
                        }
                    }),
                    None,
                    idle,
                )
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
                .when(input, |panel| {
                    panel.child(
                        ui::field()
                            .h(px(104.))
                            .m(px(style::S3))
                            .font_family(style::MONO)
                            .child(edit.input.clone()),
                    )
                })
                .when(matches!(self.session,Some(Driver::ClickHouse(..))) && edit.review.is_some(),|panel|{
                    panel.child(div().text_color(style::warn()).p(px(style::S3)).child("ClickHouse cannot roll back mutations. Concurrent changes can alter the number of matching rows."))
                })
                .when_some(edit.review.as_ref(), |panel, (_, sql)| {
                    panel.child(
                        div()
                            .id("remote-update-source")
                            .max_h(px(160.))
                            .overflow_scroll()
                            .p(px(style::S4))
                            .font_family(style::MONO)
                            .text_size(px(style::FONT_DATA))
                            .child(sql.clone()),
                    )
                })
                .child(bar),
        )
    }
}

/// The parent owns navigation. A new page invalidates every old draft,
/// including the case where the connection was replaced under the tab.
#[derive(Default)]
pub(crate) struct Binding {
    view: Option<Entity<GridChanges>>,
    _listeners: Vec<Subscription>,
}
impl Binding {
    pub fn new<T: 'static>(
        host: &Arc<Host>,
        grid: &Entity<ResultGrid>,
        namespace: &str,
        table: &str,
        window: &mut Window,
        cx: &mut Context<T>,
        reload: fn(&mut T, &mut Context<T>),
    ) -> Self {
        let view = cx.new(|cx| {
            GridChanges::new(
                host.clone(),
                grid.clone(),
                namespace.to_owned(),
                table.to_owned(),
                window,
                cx,
            )
        });
        let events = cx.subscribe(&view, move |this, _, _: &Reload, cx| reload(this, cx));
        let updates = cx.observe(&view, |_, _, cx| cx.notify());
        Self {
            view: Some(view),
            _listeners: vec![events, updates],
        }
    }
    pub fn view(&self) -> Option<Entity<GridChanges>> {
        self.view.clone()
    }
    pub fn busy(&self, cx: &gpui::App) -> bool {
        self.view.as_ref().is_some_and(|v| v.read(cx).busy())
    }
    pub fn detach(&self, cx: &mut gpui::App) {
        if let Some(view) = &self.view {
            view.update(cx, |v, cx| v.detach(cx));
        }
    }
    pub fn bind(&self, session: Driver, columns: &[String], rows: usize, cx: &mut gpui::App) {
        if let Some(view) = &self.view {
            view.update(cx, |v, cx| v.bind(session, columns.to_owned(), rows, cx));
        }
    }
}
