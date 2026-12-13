//! Explicit retained-result export. The immutable selection and all derived
//! buffers reserve shared retention until the joined job has finished.
mod exchange;
mod structure;
mod tables;
mod whole;
pub(crate) use structure::PinnedStructure;
pub(crate) use tables::PinnedTable;
mod file_exchange;
use crate::{
    accessible_editor::{AccessibleEditor, fresh_editor},
    controller::Host,
    result_export::{self, Completeness, Encoding, ExportTable, Format, Options, Scope, SqlTarget},
    results::encoded_size,
};
use dbunk_lib::backend::dataset::Dataset;
use dbunk_lib::backend::export_configurations::ExportCompression;
use dbunk_lib::backend::{result_files as files, table_stream::Format as StreamFormat};
use editor::{Editor, EditorEvent, EditorMode};
pub(crate) use exchange::Pinned;
use exchange::{Exchange, Mode};
use gpui::{
    Context, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Role,
    Subscription, Window, div, prelude::*,
};
use multi_buffer::MultiBufferOffset;
use std::{cell::Cell, rc::Rc, sync::Arc};
use whole::Whole;
const RESERVATION: usize = 36 * 1024 * 1024;
const WORKSPACE_BYTES: usize = 128 * 1024 * 1024;
const FIELD_BYTES: usize = 8192;
const HISTORY_REFRESH: usize = 512 * 1024;
const HISTORY_LIMIT: usize = 1024 * 1024;
const FIELD_LABELS: [&str; 2] = ["Export NULL token", "SQL export table name"];

#[derive(Debug, PartialEq, Eq)]
enum FieldChange {
    Keep,
    Refresh,
    Refuse,
}
struct FieldHistory {
    committed: String,
    previous_len: usize,
    cost: usize,
}
impl FieldHistory {
    fn new(value: String) -> Self {
        Self {
            previous_len: value.len(),
            committed: value,
            cost: 0,
        }
    }
    fn change(&mut self, length: usize, marked: bool, edited: bool) -> FieldChange {
        if edited {
            // Full old/new lengths overcount replaced text, including deletions
            // retained by the CRDT. Charge even empty edits for operation history.
            self.cost = self
                .cost
                .saturating_add(self.previous_len)
                .saturating_add(length)
                .saturating_add(256);
            self.previous_len = length;
        }
        if length > FIELD_BYTES || (marked && self.cost >= HISTORY_LIMIT) {
            FieldChange::Refuse
        } else if !marked && self.cost >= HISTORY_REFRESH {
            FieldChange::Refresh
        } else {
            FieldChange::Keep
        }
    }
}

fn field_editor(
    value: &str,
    index: usize,
    read_only: bool,
    window: &mut Window,
    cx: &mut Context<ExportView>,
) -> (Entity<Editor>, Entity<AccessibleEditor>) {
    let editor = cx.new(|cx| {
        let mut editor = fresh_editor(value, EditorMode::SingleLine, window, cx);
        editor.set_read_only(read_only);
        editor
    });
    let accessible =
        cx.new(|cx| AccessibleEditor::field(editor.clone(), FIELD_LABELS[index], false, cx));
    (editor, accessible)
}
struct Reservation {
    budget: Rc<Cell<usize>>,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget
            .set(self.budget.get().saturating_sub(RESERVATION));
    }
}
pub struct Capture {
    data: Arc<Dataset>,
    target: Option<(String, String)>,
    lease: Option<Rc<Reservation>>,
}
impl Capture {
    pub(crate) fn whole_only(target: (String, String)) -> Self {
        Self {
            target: Some(target),
            lease: None,
            data: Arc::new(Dataset {
                truncated: true,
                ..Default::default()
            }),
        }
    }

    pub fn new(
        table: &ExportTable<'_>,
        types: Vec<String>,
        target: Option<(String, String)>,
        budget: Rc<Cell<usize>>,
    ) -> Result<Self, String> {
        if target
            .as_ref()
            .is_some_and(|(schema, name)| schema.len() > FIELD_BYTES || name.len() > FIELD_BYTES)
        {
            return Err("SQL export table name exceeds 8 KiB".into());
        }
        if table.columns.is_empty()
            || table.columns.len() > 1024
            || table.rows.len() > 100_000
            || table.columns.len().saturating_mul(table.rows.len() + 1) > 100_000
        {
            return Err("Export snapshot exceeds 100,000 cells including headings".into());
        }
        let indexes = table.source_columns.map_or_else(
            || (0..table.columns.len()).collect::<Vec<_>>(),
            <[usize]>::to_vec,
        );
        if indexes.len() != table.columns.len()
            || (!types.is_empty() && types.len() != indexes.len())
        {
            return Err("Export column projection is stale".into());
        }
        let mut bytes = encoded_size(&(table.columns, &target, &types));
        for row in table.rows {
            for &index in &indexes {
                bytes = bytes.saturating_add(encoded_size(
                    row.get(index).ok_or("Export row projection is stale")?,
                ));
            }
            if bytes > result_export::MAX_EXPORT_BYTES {
                return Err("Export snapshot exceeds 8 MiB".into());
            }
        }
        if bytes > result_export::MAX_EXPORT_BYTES
            || RESERVATION > WORKSPACE_BYTES.saturating_sub(budget.get())
        {
            return Err(
                "Export needs 36 MiB of shared retention; clear results or close another tool"
                    .into(),
            );
        }
        budget.set(budget.get() + RESERVATION);
        let lease = Rc::new(Reservation { budget });
        let data = Arc::new(Dataset {
            types,
            columns: table.columns.iter().map(|s| (*s).to_owned()).collect(),
            rows: table
                .rows
                .iter()
                .map(|row| indexes.iter().map(|&i| row[i].clone()).collect())
                .collect(),
            truncated: table.completeness == Completeness::Partial,
        });
        Ok(Self {
            data,
            lease: Some(lease),
            target,
        })
    }
}
#[derive(Clone, Copy)]
enum GridFormat {
    Text(Format),
    Xlsx,
    Stream(StreamFormat),
}
const FORMATS: [(GridFormat, &str); 11] = [
    (GridFormat::Text(Format::FileCsv), "csv"),
    (GridFormat::Text(Format::Json), "json"),
    (GridFormat::Text(Format::Sql), "sql"),
    (GridFormat::Text(Format::Html), "html"),
    (GridFormat::Text(Format::Markdown), "md"),
    (GridFormat::Text(Format::Txt), "txt"),
    (GridFormat::Text(Format::FileTsv), "tsv"),
    (GridFormat::Xlsx, "xlsx"),
    (GridFormat::Stream(StreamFormat::Xml), "xml"),
    (GridFormat::Stream(StreamFormat::Parquet), "parquet"),
    (GridFormat::Stream(StreamFormat::JsonLines), "jsonl"),
];
#[derive(Clone, Copy)]
enum Action {
    Panel(Mode),
    CompareFiles(bool),
    ScriptFile(bool),
    PinStructure,
    StructureDiff(bool),
    ClearStructure,
    PinTable,
    CompareTables,
    ClearTable,
    PinSubset,
    CycleSubset,
    SavePin,
    Pin,
    ClearPin,
    Engine,
    Preview,
    Reset,
    Format,
    Encoding,
    Compression,
    Save,
    Cancel,
    Close,
}
pub struct Close;
pub struct ExportView {
    exchange: Exchange,
    whole: Option<Whole>,
    pg_connection: Option<String>,
    view_only: bool,
    capture: Capture,
    host: Arc<Host>,
    format: usize,
    encoding: Encoding,
    gzip: bool,
    null: Entity<Editor>,
    null_accessible: Entity<AccessibleEditor>,
    target: Entity<Editor>,
    target_accessible: Entity<AccessibleEditor>,
    root: FocusHandle,
    buttons: Vec<FocusHandle>,
    busy: bool,
    cancellation: Option<files::Cancellation>,
    status: String,
    field_history: [FieldHistory; 2],
    field_events: Vec<Subscription>,
    field_notice: Option<String>,
}
impl EventEmitter<Close> for ExportView {}
impl ExportView {
    pub fn new(
        capture: Capture,
        driver: Option<crate::grid_changes_view::Driver>,
        pg_connection: Option<String>,
        view_only: bool,
        host: Arc<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let target_value = capture
            .target
            .as_ref()
            .map_or("table_name", |(_, t)| t)
            .to_owned();
        let (null, null_accessible) = field_editor(result_export::FILE_NULL, 0, false, window, cx);
        let (target, target_accessible) = field_editor(&target_value, 1, false, window, cx);
        let status = format!(
            "{} captured rows. Retained values only{}.",
            capture.data.rows.len(),
            if capture.data.truncated {
                ". Source is partial"
            } else {
                ""
            }
        );
        let whole = driver
            .zip(capture.target.clone())
            .map(|(session, (namespace, table))| Whole {
                session,
                namespace,
                table,
                format: 0,
                compression: ExportCompression::None,
            });
        let mut view = Self {
            whole,
            pg_connection,
            view_only,
            exchange: Exchange::new(&capture, window, cx),
            capture,
            host,
            format: 0,
            encoding: Encoding::Utf8,
            gzip: false,
            null,
            null_accessible,
            target,
            target_accessible,
            root: cx.focus_handle(),
            buttons: (0..30).map(|_| cx.focus_handle()).collect(),
            busy: false,
            cancellation: None,
            status,
            field_history: [
                FieldHistory::new(result_export::FILE_NULL.into()),
                FieldHistory::new(target_value),
            ],
            field_events: vec![],
            field_notice: None,
        };
        if view.capture.lease.is_none() {
            view.exchange.mode = Mode::Whole;
            view.status = "Grid capture exceeds the limit. Whole-table export is available.".into();
        }
        for index in 0..2 {
            let subscription = view.subscribe_field(index, window, cx);
            view.field_events.push(subscription);
        }
        view
    }
    fn field(&self, index: usize) -> &Entity<Editor> {
        if index == 0 { &self.null } else { &self.target }
    }
    fn subscribe_field(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            self.field(index),
            window,
            move |this, editor, event, window, cx| {
                if editor != this.field(index) {
                    return;
                }
                let edited = matches!(event, EditorEvent::BufferEdited);
                if edited
                    || matches!(
                        event,
                        EditorEvent::InputHandled { .. }
                            | EditorEvent::SelectionsChanged { .. }
                            | EditorEvent::Blurred
                    )
                {
                    this.check_field(index, edited, window, cx);
                }
            },
        )
    }
    fn check_field(
        &mut self,
        index: usize,
        edited: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.field(index).clone();
        let length = editor.read(cx).buffer().read(cx).len(cx).0;
        let marked = editor.update(cx, |editor, cx| {
            editor.marked_text_range(window, cx).is_some()
        });
        let change = self.field_history[index].change(length, marked, edited);
        if change == FieldChange::Keep {
            if !marked {
                self.field_history[index].committed = editor.read(cx).text(cx);
            }
            return;
        }
        let refused = change == FieldChange::Refuse;
        let value = if refused {
            self.field_history[index].committed.clone()
        } else {
            editor.read(cx).text(cx)
        };
        let focus = editor.focus_handle(cx).is_focused(window);
        let selection = editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            editor.selections.newest::<MultiBufferOffset>(&snapshot)
        });
        let (anchor, head) = if refused {
            (value.len(), value.len())
        } else if selection.reversed {
            (selection.end.0, selection.start.0)
        } else {
            (selection.start.0, selection.end.0)
        };
        // Zed's forget_transaction only drops undo entries; a fresh buffer also
        // releases deleted CRDT text. This happens at a threshold, not each edit.
        let (replacement, accessible) = field_editor(&value, index, self.busy, window, cx);
        replacement.update(cx, |editor, cx| {
            editor.change_selections(
                editor::SelectionEffects::no_scroll(),
                window,
                cx,
                |selections| {
                    selections.select_ranges([MultiBufferOffset(anchor)..MultiBufferOffset(head)]);
                },
            )
        });
        if focus {
            window.focus(&replacement.focus_handle(cx), cx);
        }
        if index == 0 {
            self.null = replacement;
            self.null_accessible = accessible;
        } else {
            self.target = replacement;
            self.target_accessible = accessible;
        }
        self.field_history[index] = FieldHistory::new(value);
        // Defer replacing the subscription until this listener has returned.
        cx.defer_in(window, move |this, window, cx| {
            this.field_events[index] = this.subscribe_field(index, window, cx);
        });
        self.field_notice = Some(format!(
            "{}: {}",
            FIELD_LABELS[index],
            if refused {
                "edit refused at the 8 KiB text or 1 MiB history limit; restored the last committed value and cleared undo history"
            } else {
                "undo history cleared at its size limit; current text and selection preserved"
            }
        ));
        cx.notify();
    }
    pub fn focus(&self) -> FocusHandle {
        self.buttons[if self.capture.lease.is_none() { 14 } else { 6 }].clone()
    }
    pub fn contains_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.root.contains_focused(window, cx)
    }
    fn parquet(&self) -> bool {
        if self.exchange.mode == Mode::Whole {
            self.whole.as_ref().is_some_and(Whole::parquet)
        } else {
            matches!(
                FORMATS[self.format].0,
                GridFormat::Stream(StreamFormat::Parquet)
            )
        }
    }
    fn compression_name(&self) -> &'static str {
        if self.parquet() {
            "Snappy"
        } else if self.gzip {
            "gzip"
        } else {
            "none"
        }
    }
    fn enabled(&self, action: Action) -> bool {
        match action {
            Action::Close => true,
            Action::StructureDiff(true) if self.view_only => false,
            Action::StructureDiff(_) | Action::ClearStructure => {
                !self.busy && self.host.pinned_structure.lock().unwrap().is_some()
            }
            Action::Panel(Mode::Structure) => !self.busy && self.can_read_structure(),
            Action::Panel(Mode::Whole) => !self.busy && self.whole.is_some(),
            Action::Panel(Mode::Compare) => !self.busy,
            Action::Panel(_) => !self.busy && self.capture.lease.is_some(),
            Action::Cancel => self.busy,
            Action::Pin if matches!(self.exchange.mode, Mode::Whole | Mode::Structure) => false,
            Action::Pin | Action::Preview => {
                !self.busy && !self.capture.data.truncated && self.capture.data.rows.len() <= 10_000
            }
            Action::PinTable => !self.busy && self.can_read_structure(),
            Action::CompareTables | Action::PinSubset | Action::CycleSubset => {
                !self.busy
                    && self.can_read_structure()
                    && self.host.pinned_table.lock().unwrap().is_some()
            }
            Action::SavePin | Action::ClearTable => {
                !self.busy && self.host.pinned_table.lock().unwrap().is_some()
            }
            Action::ClearPin => !self.busy && self.host.pinned_result.lock().unwrap().is_some(),
            Action::Engine => !self.busy && self.exchange.artifact.is_none(),
            Action::Encoding => !self.busy && matches!(FORMATS[self.format].0, GridFormat::Text(_)),
            Action::Compression => {
                !self.busy && (self.exchange.mode == Mode::Whole || !self.parquet())
            }
            _ => !self.busy,
        }
    }
    fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled(action) {
            return;
        }
        match action {
            Action::Format if self.exchange.mode == Mode::Whole => self.next_stream_format(),
            Action::PinTable | Action::CompareTables | Action::PinSubset => {
                self.table_operation(action, window, cx)
            }
            Action::CycleSubset => self.exchange.next_subset(),
            Action::SavePin => self.save_whole(true, window, cx),
            Action::ClearTable => {
                self.host.pinned_table.lock().unwrap().take();
                self.status = "Whole-table pin cleared".into();
            }
            Action::PinStructure | Action::StructureDiff(_) => {
                self.read_structure(action, window, cx)
            }
            Action::ClearStructure => {
                self.host.pinned_structure.lock().unwrap().take();
                self.status = "Structure pin cleared".into();
            }
            Action::CompareFiles(tab) | Action::ScriptFile(tab) => {
                self.exchange_files(tab, window, cx)
            }
            Action::Save if self.exchange.mode == Mode::Whole => self.save_whole(false, window, cx),
            Action::Format => self.format = (self.format + 1) % FORMATS.len(),
            Action::Encoding => {
                self.encoding = if self.encoding == Encoding::Utf8 {
                    Encoding::Utf16Le
                } else {
                    Encoding::Utf8
                }
            }
            Action::Compression if self.exchange.mode == Mode::Whole => {
                if let Some(whole) = &mut self.whole {
                    whole.compression = whole.compression.next(true, whole.compressed());
                }
            }
            Action::Compression => self.gzip = !self.gzip,
            Action::Close => {
                if let Some(token) = &self.cancellation {
                    token.cancel();
                }
                cx.emit(Close);
            }
            Action::Cancel => {
                if let Some(token) = &self.cancellation {
                    token.cancel();
                }
                self.status="Cancellation requested; a file already admitted for publication may still finish".into();
            }
            Action::Save => self.save(window, cx),
            other => self.exchange_action(other, window, cx),
        }
        cx.notify();
    }
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.null.read(cx).buffer().read(cx).len(cx).0 > FIELD_BYTES
            || self.target.read(cx).buffer().read(cx).len(cx).0 > FIELD_BYTES
        {
            self.status = "Export field exceeds 8 KiB".into();
            return;
        }
        let artifact = self.exchange.artifact.clone();
        let generated = artifact.is_some();
        if self.exchange.mode != Mode::File && artifact.is_none() {
            return;
        }
        let sql_target = self.capture.target.clone();
        let null = self.null.read(cx).text(cx);
        let target = self.target.read(cx).text(cx);
        let format = self.format;
        if !generated
            && let GridFormat::Text(kind) = FORMATS[format].0
            && let Err(error) = kind.validate_null(&null)
        {
            self.status = error.to_string();
            return;
        }
        let encoding = self.encoding;
        let gzip = self.gzip && !self.parquet();
        let compression = if gzip {
            files::Compression::Gzip
        } else {
            files::Compression::None
        };
        let name = format!(
            "result.{}{}",
            FORMATS[format].1,
            if gzip { ".gz" } else { "" }
        );
        let (name, compression) = match artifact.as_ref() {
            Some(a) => (a.file.to_owned(), files::Compression::None),
            None => (name, compression),
        };
        let picker = cx.prompt_for_new_path(std::path::Path::new("/tmp"), Some(&name));
        let token = files::Cancellation::default();
        self.cancellation = Some(token.clone());
        self.busy = true;
        self.null.update(cx, |e, _| e.set_read_only(true));
        self.target.update(cx, |e, _| e.set_read_only(true));
        let host = self.host.clone();
        let data = self.capture.data.clone();
        let lease = self.capture.lease.clone();
        // Detached UI waiter retains the payload allowance even if this view is
        // closed. Host owns and joins the actual blocking job during shutdown.
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(path))) if !token.is_cancelled() => {
                    let operation = move |cancel: &files::Cancellation| {
                        let headings = data.columns.iter().map(String::as_str).collect::<Vec<_>>();
                        let rows = data.rows.iter().map(Vec::as_slice).collect::<Vec<_>>();
                        let source = files::Source {
                            completeness: if data.truncated {
                                files::Completeness::Partial
                            } else {
                                files::Completeness::Complete
                            },
                            scope: files::Scope::RetainedRows,
                            row_count: data.rows.len(),
                        };
                        let prepared = if let Some(generated) = artifact {
                            files::prepare_bytes(
                                generated.content.as_bytes().to_owned(),
                                compression,
                                source,
                                cancel,
                            )
                        } else if let GridFormat::Stream(format) = FORMATS[format].0 {
                            files::prepare_table(
                                format,
                                &data.columns,
                                &data.rows,
                                compression,
                                source,
                                cancel,
                            )
                        } else if let GridFormat::Text(format) = FORMATS[format].0 {
                            let table = ExportTable {
                                columns: &headings,
                                rows: &rows,
                                source_columns: None,
                                completeness: if data.truncated {
                                    Completeness::Partial
                                } else {
                                    Completeness::Complete
                                },
                            };
                            let mut options = Options::new(format);
                            options.encoding = encoding;
                            options.scope = Scope::RetainedRows;
                            options.null_as = &null;
                            options.sql_target = Some(SqlTarget {
                                schema: sql_target.as_ref().map(|(s, _)| s.as_str()),
                                table: &target,
                            });
                            let export = result_export::export(&table, &options)
                                .map_err(|e| e.to_string())?;
                            files::prepare_bytes(export.bytes, compression, source, cancel)
                        } else {
                            files::prepare_xlsx(
                                &files::XlsxTable {
                                    columns: &headings,
                                    rows: &rows,
                                    source_columns: None,
                                    sheet_name: "Export",
                                    null_as: &null,
                                    source,
                                },
                                compression,
                                cancel,
                            )
                        }
                        .map_err(|e| e.to_string())?;
                        files::publish_new(prepared, &path, cancel).map_err(|e| e.to_string())
                    };
                    match host.files.start(&host.runtime, token.clone(), operation) {
                        Ok(job) => job.finish().await.map(|published| {
                            if generated {
                                return format!(
                                    "Saved {} bytes to {}",
                                    published.bytes,
                                    published.path.display()
                                );
                            }
                            format!(
                                "Saved {} bytes to {}. Captured retained rows only{}.",
                                published.bytes,
                                published.path.display(),
                                if published.source.completeness == files::Completeness::Partial {
                                    "; partial source"
                                } else {
                                    ""
                                }
                            )
                        }),
                        Err(error) => Err(error.to_owned()),
                    }
                }
                Ok(Ok(_)) => Ok("Export cancelled".into()),
                _ => Err("Export picker failed".into()),
            };
            drop(lease);
            this.update_in(cx, |this, _, cx| {
                this.busy = false;
                this.cancellation = None;
                this.null.update(cx, |e, _| e.set_read_only(false));
                this.target.update(cx, |e, _| e.set_read_only(false));
                this.status = result.unwrap_or_else(|e| format!("Export refused: {e}"));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
    fn button(
        &self,
        index: usize,
        label: String,
        action: Action,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let enabled = self.enabled(action);
        let weak = cx.entity().downgrade();
        crate::ui::tool_button(
            ("export-action", index),
            label,
            matches!(action, Action::Save).then_some("icons/download.svg"),
            enabled,
            matches!(action, Action::Save)
                || matches!(action,Action::Panel(mode) if mode==self.exchange.mode),
        )
        .track_focus(&self.buttons[index])
        .tab_stop(enabled)
        .tab_index(0)
        .on_click(cx.listener(move |this, _, window, cx| this.activate(action, window, cx)))
        .on_a11y_action(gpui::accesskit::Action::Click, move |_, window, cx| {
            weak.update(cx, |this, cx| this.activate(action, window, cx))
                .ok();
        })
        .into_any_element()
    }
}
impl Drop for ExportView {
    fn drop(&mut self) {
        if let Some(token) = &self.cancellation {
            token.cancel();
        }
    }
}
impl Render for ExportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("retained-export")
            .role(Role::Group)
            .aria_label("Export captured retained rows")
            .track_focus(&self.root)
            .flex()
            .flex_col()
            .size_full()
            .bg(crate::style::bg())
            .text_color(crate::style::text())
            .text_sm()
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                for editor in [&this.null, &this.target] {
                    if editor.focus_handle(cx).is_focused(window)
                        && editor
                            .update(cx, |e, cx| e.marked_text_range(window, cx))
                            .is_some()
                    {
                        return;
                    }
                }
                if this
                    .exchange
                    .fields()
                    .iter()
                    .any(|field| field.update(cx, |field, cx| field.composing(window, cx)))
                {
                    return;
                }
                let m = &event.keystroke.modifiers;
                if m.control || m.alt || m.platform {
                    return;
                }
                if event.keystroke.key == "escape" {
                    this.activate(Action::Close, window, cx);
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key != "tab" {
                    return;
                }
                let mode = this.exchange.mode;
                let mut handles = vec![];
                for (i, action) in [
                    Action::Format,
                    Action::Encoding,
                    Action::Compression,
                    Action::Save,
                    Action::Cancel,
                    Action::Close,
                    Action::Panel(Mode::File),
                    Action::Panel(Mode::Compare),
                    Action::Panel(Mode::Insert),
                    Action::Pin,
                    Action::ClearPin,
                    Action::Engine,
                    Action::Preview,
                    Action::Reset,
                    Action::Panel(Mode::Whole),
                    Action::CompareFiles(false),
                    Action::CompareFiles(true),
                    Action::Panel(Mode::Structure),
                    Action::PinStructure,
                    Action::StructureDiff(false),
                    Action::StructureDiff(true),
                    Action::ClearStructure,
                    Action::ScriptFile(false),
                    Action::ScriptFile(true),
                    Action::PinTable,
                    Action::CompareTables,
                    Action::ClearTable,
                    Action::PinSubset,
                    Action::CycleSubset,
                    Action::SavePin,
                ]
                .into_iter()
                .enumerate()
                {
                    let visible = match action {
                        Action::Format | Action::Compression => {
                            matches!(mode, Mode::File | Mode::Whole)
                        }
                        Action::Encoding => mode == Mode::File,
                        Action::Panel(Mode::Whole) => this.whole.is_some(),
                        Action::Panel(Mode::Structure) => this.can_read_structure(),
                        Action::PinStructure
                        | Action::StructureDiff(_)
                        | Action::ClearStructure => {
                            mode == Mode::Structure && this.exchange.artifact.is_none()
                        }
                        Action::ScriptFile(_) => {
                            mode == Mode::Insert && this.exchange.artifact.is_none()
                        }
                        Action::PinTable
                        | Action::CompareTables
                        | Action::ClearTable
                        | Action::CycleSubset
                        | Action::SavePin
                        | Action::PinSubset => {
                            mode == Mode::Compare
                                && this.can_read_structure()
                                && this.exchange.artifact.is_none()
                        }
                        Action::CompareFiles(_) => {
                            mode == Mode::Compare && this.exchange.artifact.is_none()
                        }
                        Action::Engine => mode == Mode::Insert,
                        Action::Save => {
                            matches!(mode, Mode::File | Mode::Whole)
                                || this.exchange.artifact.is_some()
                        }
                        Action::Preview => {
                            matches!(mode, Mode::Compare | Mode::Insert)
                                && this.exchange.artifact.is_none()
                        }
                        Action::Reset => this.exchange.artifact.is_some(),
                        _ => true,
                    };
                    if visible && this.enabled(action) {
                        handles.push(this.buttons[i].clone());
                    }
                }
                if mode == Mode::File {
                    handles.extend([this.null.focus_handle(cx), this.target.focus_handle(cx)]);
                } else {
                    handles.extend(this.exchange.fields().iter().map(|f| f.focus_handle(cx)));
                }
                let current = handles.iter().position(|h| h.is_focused(window));
                let next = if m.shift {
                    current.map_or(handles.len() - 1, |i| {
                        (i + handles.len() - 1) % handles.len()
                    })
                } else {
                    current.map_or(0, |i| (i + 1) % handles.len())
                };
                window.focus(&handles[next], cx);
                cx.stop_propagation();
            }))
            .child(self.exchange_bar(cx))
            .when(self.exchange.mode == Mode::Whole, |root| {
                root.child(self.whole_body(cx))
            })
            .when(
                matches!(
                    self.exchange.mode,
                    Mode::Compare | Mode::Insert | Mode::Structure
                ),
                |root| root.child(self.exchange_body(cx)),
            )
            .when(self.exchange.mode == Mode::File, |root| {
                root.child(
                    crate::ui::toolbar()
                        .child(self.button(
                            0,
                            format!("Format: {}", FORMATS[self.format].1),
                            Action::Format,
                            cx,
                        ))
                        .child(self.button(
                            1,
                            format!(
                                "Encoding: {}",
                                if self.parquet()
                                    || matches!(FORMATS[self.format].0, GridFormat::Xlsx)
                                {
                                    "binary"
                                } else if self.encoding == Encoding::Utf8
                                    || matches!(FORMATS[self.format].0, GridFormat::Stream(_))
                                {
                                    "UTF-8"
                                } else {
                                    "UTF-16LE"
                                }
                            ),
                            Action::Encoding,
                            cx,
                        ))
                        .child(self.button(
                            2,
                            format!("Compression: {}", self.compression_name()),
                            Action::Compression,
                            cx,
                        ))
                        .child(crate::ui::separator())
                        .child(self.button(3, "Save new file".into(), Action::Save, cx))
                        .child(self.button(4, "Cancel export".into(), Action::Cancel, cx))
                        .child(self.button(5, "Results".into(), Action::Close, cx)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(gpui::px(crate::style::S2))
                        .px(gpui::px(crate::style::S4))
                        .py(gpui::px(crate::style::S4))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(gpui::px(crate::style::S4))
                                .child(
                                    div()
                                        .w(gpui::px(110.))
                                        .text_color(crate::style::dim())
                                        .child("NULL token"),
                                )
                                .child(
                                    crate::ui::field()
                                        .flex_1()
                                        .max_w(gpui::px(360.))
                                        .font_family(crate::style::MONO)
                                        .child(self.null_accessible.clone()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(gpui::px(crate::style::S4))
                                .child(
                                    div()
                                        .w(gpui::px(110.))
                                        .text_color(crate::style::dim())
                                        .child("SQL table name"),
                                )
                                .child(
                                    crate::ui::field()
                                        .flex_1()
                                        .max_w(gpui::px(360.))
                                        .font_family(crate::style::MONO)
                                        .child(self.target_accessible.clone()),
                                ),
                        )
                        .children(self.field_notice.as_ref().map(|notice| {
                            div()
                                .id("export-field-notice")
                                .role(Role::Label)
                                .aria_label(notice.clone())
                                .text_color(crate::style::warn())
                                .child(notice.clone())
                        })),
                )
                .child(crate::ui::grow())
            })
            .child(
                crate::ui::status_line().child(
                    div()
                        .id("export-status")
                        .role(Role::Label)
                        .aria_label(self.status.clone())
                        .child(self.status.clone()),
                ),
            )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_limits_refuse_without_changing_committed_text() {
        let mut history = FieldHistory::new("雪".into());
        assert_eq!(history.change(FIELD_BYTES, false, true), FieldChange::Keep);
        assert_eq!(
            history.change(FIELD_BYTES + 1, true, true),
            FieldChange::Refuse
        );
        assert_eq!(history.committed, "雪");
        let mut history = FieldHistory::new(String::new());
        history.cost = HISTORY_LIMIT - 256;
        assert_eq!(history.change(0, true, true), FieldChange::Refuse);
    }
    #[test]
    fn history_refresh_waits_for_composition_and_counts_deletions() {
        let mut history = FieldHistory::new("x".repeat(FIELD_BYTES));
        history.cost = HISTORY_REFRESH - FIELD_BYTES;
        assert_eq!(history.change(0, true, true), FieldChange::Keep);
        assert!(history.cost >= HISTORY_REFRESH);
        assert_eq!(history.change(0, false, false), FieldChange::Refresh);
        let fresh = FieldHistory::new("retained text".into());
        assert_eq!(fresh.cost, 0);
        assert_eq!(fresh.committed, "retained text");
    }
    #[test]
    fn snapshot_projects_exact_values_and_retains_budget_until_last_owner() {
        let budget = Rc::new(Cell::new(19));
        let row = vec![Some("hidden".into()), None, Some("雪'\\n".into())];
        let rows = [row.as_slice()];
        let table = ExportTable {
            columns: &["value", "nullable"],
            rows: &rows,
            source_columns: Some(&[2, 1]),
            completeness: Completeness::Partial,
        };
        assert!(Capture::new(&table, vec!["int".into()], None, budget.clone()).is_err());
        let capture = Capture::new(
            &table,
            vec!["text".into(), "int".into()],
            None,
            budget.clone(),
        )
        .unwrap();
        assert_eq!(capture.data.types, ["text", "int"]);
        assert_eq!(capture.data.rows[0], vec![Some("雪'\\n".into()), None]);
        assert!(capture.data.truncated);
        let lease = capture.lease.clone();
        drop(capture);
        assert_eq!(budget.get(), 19 + RESERVATION);
        drop(lease);
        assert_eq!(budget.get(), 19);
        budget.set(WORKSPACE_BYTES);
        assert!(Capture::new(&table, vec![], None, budget.clone()).is_err());
        assert_eq!(budget.get(), WORKSPACE_BYTES);
    }
}
