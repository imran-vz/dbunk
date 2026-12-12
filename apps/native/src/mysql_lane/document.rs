//! MySQL documents: query, table data, structure and object definition.
//! Each borrows the lane's session; with no session it keeps its content and
//! refuses new requests until the lane connects again. Queries and pages
//! carry a request id, so Stop and closing the tab cancel only this
//! document's request.
use super::model::{Load, ObjectRef};
use super::statements;
use crate::grid_changes_view::{Binding, Driver};
use crate::{
    accessible_editor::AccessibleEditor,
    controller::Host,
    grid::ResultGrid,
    schema_edit_view::{Channel, SchemaEditEvent, SchemaEditView},
    structure_table::{
        self, ColumnSpec, KEYED_COLUMNS, SectionTable, Shown, Tone, clip, faint, fill, fixed,
        key_tag, mono, nullable, optional, ordinal, referential, tag, tags, text,
    },
    style, ui,
    workbench::{RunScript, RunStatement, StopQuery},
};
use dbunk_lib::backend::QueryEvent;
use dbunk_lib::backend::StatementClassSummary;
use dbunk_lib::backend::mysql_sessions::{
    MYSQL_MAX_PAGE_ROWS, MySqlCancel, MySqlRequestId, MySqlResult, MySqlSession, MySqlSessionError,
    MySqlStructure,
};
use dbunk_lib::backend::schema_edit::{SchemaEditRequest, SchemaEditSource};
use editor::Editor;
use gpui::{
    ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, Role, SharedString,
    Subscription, Task, Window, div, prelude::*, px,
};
use language::Buffer;
use multi_buffer::MultiBufferOffset;
use std::{cell::Cell, rc::Rc, sync::Arc};

/// Rows per data page.
const PAGE_ROWS: u32 = 200;
const _: () = assert!(PAGE_ROWS <= MYSQL_MAX_PAGE_ROWS);

/// The structure draft editor alters base tables only.
fn structure_editable(object: &ObjectRef) -> bool {
    object.kind == dbunk_lib::backend::mysql_sessions::MySqlObjectKind::Table
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocKind {
    Query,
    Data(ObjectRef),
    Structure(ObjectRef),
    Definition(ObjectRef),
}

impl DocKind {
    pub fn icon(&self) -> &'static str {
        match self {
            DocKind::Query => "icons/terminal.svg",
            DocKind::Data(_) => "icons/table.svg",
            DocKind::Structure(_) => "icons/list_tree.svg",
            DocKind::Definition(_) => "icons/code.svg",
        }
    }
}

pub enum DocEvent {
    Tool(&'static str, &'static str, Option<String>),
    Latency(u64),
    Structure(ObjectRef),
    Data(ObjectRef),
}

/// Data page navigation.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Sort(String),
    Reload,
    Next,
    Previous,
}

struct Query {
    editor: Entity<Editor>,
    accessible: Entity<AccessibleEditor>,
    database: Option<String>,
    databases: Vec<String>,
    picking: bool,
    /// Script waiting for an explicit policy confirmation.
    confirm: Option<(String, Vec<StatementClassSummary>)>,
}

pub struct MySqlDocument {
    tools_visible: bool,
    host: Arc<Host>,
    kind: DocKind,
    session: Option<MySqlSession>,
    focus: FocusHandle,
    query: Option<Query>,
    grid: Entity<ResultGrid>,
    changes: Binding,
    order: Option<(String, bool)>,
    _headers: Subscription,
    has_result: bool,
    /// First row of the shown page.
    offset: u64,
    /// Rows the shown page kept.
    rows: usize,
    /// Where the next page starts (after the rows actually kept), if any.
    next_offset: Option<u64>,
    /// Start offsets of the pages before this one, for Previous.
    history: Vec<u64>,
    /// Section tables, built once per load.
    structure: Load<Vec<SectionTable>>,
    definition: Load<SharedString>,
    status: String,
    error: Option<String>,
    running: Option<Task<()>>,
    /// The query or page request behind `running`.
    request: Option<MySqlRequestId>,
    cancel: Option<Task<()>>,
    loads: Vec<Task<()>>,
    /// Plan 033 structure draft (Structure documents); in memory only.
    schema_edit: Option<Entity<SchemaEditView>>,
    _schema_edit_events: Option<Subscription>,
    editing: bool,
}

impl EventEmitter<DocEvent> for MySqlDocument {}

impl MySqlDocument {
    pub fn new(
        host: Arc<Host>,
        kind: DocKind,
        session: Option<MySqlSession>,
        database: Option<String>,
        databases: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let query = (kind == DocKind::Query).then(|| {
            let buffer = cx.new(|cx| {
                let mut buffer = Buffer::local("", cx);
                if let Ok(language) = crate::sql::language(cx) {
                    buffer.set_language(Some(language), cx);
                }
                buffer
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, None, window, cx));
            let accessible =
                cx.new(|cx| AccessibleEditor::new(editor.clone(), "MySQL query editor", cx));
            Query {
                editor,
                accessible,
                database,
                databases,
                picking: false,
                confirm: None,
            }
        });
        let grid = cx.new(|cx| match &kind {
            DocKind::Data(obj) => ResultGrid::new_table(obj.database.clone(), obj.name.clone(), cx),
            _ => ResultGrid::new(cx),
        });
        let headers = cx.subscribe(&grid, |this, grid, event, cx| {
            if let Some(column) = grid.read(cx).header_column(event) {
                this.load_page(Step::Sort(column), cx);
            }
        });
        grid.update(cx, |grid, _| {
            grid.view_only = !matches!(&kind,DocKind::Data(obj) if structure_editable(obj));
            grid.set_export_host(host.clone());
        });
        let changes = match &kind {
            DocKind::Data(obj) if structure_editable(obj) => Binding::new(
                &host,
                &grid,
                &obj.database,
                &obj.name,
                window,
                cx,
                |this, cx| this.load_page(Step::Reload, cx),
            ),
            _ => Binding::default(),
        };
        let mut document = Self {
            tools_visible: false,
            changes,
            order: None,
            _headers: headers,
            host,
            kind,
            session: None,
            focus: cx.focus_handle(),
            query,
            grid,
            has_result: false,
            offset: 0,
            rows: 0,
            next_offset: None,
            history: Vec::new(),
            structure: Load::Idle,
            definition: Load::Idle,
            status: String::new(),
            error: None,
            running: None,
            request: None,
            cancel: None,
            loads: Vec::new(),
            schema_edit: None,
            _schema_edit_events: None,
            editing: false,
        };
        document.set_session(session, true, cx);
        document
    }

    /// `None` stops requests. A new session loads anything not yet loaded
    /// only when `load` is set (the visible document); the others load when
    /// they are selected, so a reconnect does not flood the session queue.
    pub fn set_session(
        &mut self,
        session: Option<MySqlSession>,
        load: bool,
        cx: &mut Context<Self>,
    ) {
        let connected = session.is_some();
        if !matches!((&self.session,&session),(Some(old),Some(new)) if old.same_session(new)) {
            self.changes.detach(cx);
            if matches!(self.kind, DocKind::Data(_)) {
                self.has_result = false;
            }
        }
        if let Some(view) = &self.schema_edit {
            let source = session.clone().map(SchemaEditSource::MySql);
            view.update(cx, |view, cx| view.set_source(source, cx));
        }
        self.session = session;
        if !connected {
            // Replies from the old session are dropped with their tasks.
            if self.running.take().is_some() {
                self.status = "Interrupted: disconnected".into();
            }
            self.request = None;
            self.cancel = None;
            self.loads.clear();
            if matches!(self.structure, Load::Loading) {
                self.structure = Load::Idle;
            }
            if matches!(self.definition, Load::Loading) {
                self.definition = Load::Idle;
            }
        } else if load {
            self.load_pending(cx);
        }
        cx.notify();
    }

    /// Loads what this document still lacks (after a reconnect, on select).
    pub fn load_pending(&mut self, cx: &mut Context<Self>) {
        if self.session.is_none() {
            return;
        }
        match &self.kind {
            DocKind::Query => {}
            DocKind::Data(_) if !self.has_result && self.running.is_none() => {
                self.load_page(Step::Reload, cx)
            }
            DocKind::Data(_) => {}
            DocKind::Structure(_) | DocKind::Definition(_) => self.load_details(false, cx),
        }
    }

    /// The tab is closing: its queued or running request is cancelled, so
    /// it neither keeps the shared session busy nor runs after the tab is
    /// gone. Replies are dropped with the tasks.
    pub fn abandon(&mut self) {
        self.cancel = None;
        self.loads.clear();
        let request = self.request.take();
        if self.running.take().is_none() {
            return;
        }
        if let (Some(session), Some(id)) = (self.session.clone(), request) {
            let host = self.host.clone();
            drop(self.host.runtime.spawn(async move {
                let _ = host.backend.cancel_mysql_query(&session, id).await;
            }));
        }
    }

    /// Picker choices once the tree has loaded; an unset database takes the
    /// connection default when it is listed.
    pub fn set_databases(
        &mut self,
        databases: Vec<String>,
        default: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(query) = &mut self.query {
            if query.database.is_none() {
                query.database = default.filter(|default| databases.contains(default));
            }
            query.databases = databases;
            cx.notify();
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.query {
            Some(query) => window.focus(&query.editor.focus_handle(cx), cx),
            None => window.focus(&self.focus, cx),
        }
    }

    pub fn database(&self) -> Option<&str> {
        match &self.kind {
            DocKind::Query => self.query.as_ref()?.database.as_deref(),
            DocKind::Data(o) | DocKind::Structure(o) | DocKind::Definition(o) => Some(&o.database),
        }
    }

    pub fn set_ddl(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(query) = &self.query {
            query
                .editor
                .update(cx, |editor, cx| editor.set_text(sql, window, cx));
        }
    }

    pub fn open_tool(&mut self, sql: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(query) = &self.query {
            query
                .editor
                .update(cx, |editor, cx| editor.set_text(sql, window, cx));
            self.run(false, true, cx);
        }
    }

    fn session(&mut self) -> Option<MySqlSession> {
        if self.session.is_none() {
            self.error = Some("Not connected. Connect from the sidebar first.".into());
        }
        self.session.clone()
    }

    /// Runs the selection or the statement at the cursor, or with `script`
    /// the whole editor. `confirmed` re-runs only the text the safety policy
    /// asked about; with nothing pending it does nothing.
    fn run(&mut self, confirmed: bool, script: bool, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let Some(query) = &mut self.query else {
            return;
        };
        let pending = query.confirm.take();
        let editor = query.editor.clone();
        let database = query.database.clone();
        let sql = match (confirmed, pending) {
            (true, Some((sql, _))) => sql,
            // Never run the editor text as confirmed.
            (true, None) => return,
            (false, _) => match selected_sql(&editor, script, cx) {
                Ok(sql) => sql,
                Err(message) => {
                    self.error = Some(message);
                    cx.notify();
                    return;
                }
            },
        };
        let Some(session) = self.session() else {
            cx.notify();
            return;
        };
        self.error = None;
        self.status = "Running…".into();
        let pending = sql.clone();
        let id = session.request_id();
        self.request = Some(id);
        let task = self
            .host
            .runtime
            .spawn(async move { session.query(sql, database, confirmed, id).await });
        self.running = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.finished(pending, result, cx))
                .ok();
        }));
        cx.notify();
    }

    fn finished(
        &mut self,
        sql: String,
        result: Result<Result<MySqlResult, MySqlSessionError>, tokio::task::JoinError>,
        cx: &mut Context<Self>,
    ) {
        self.running = None;
        self.request = None;
        self.cancel = None;
        match result {
            Ok(Ok(result)) => {
                cx.emit(DocEvent::Latency(result.runtime_ms));
                self.status = result_summary(&result);
                // Follow a `USE` in the script, so the next run is pinned to
                // the database this tab is actually in.
                if let (Some(query), Some(database)) = (&mut self.query, &result.database) {
                    query.database = Some(database.clone());
                }
                self.show(&result, cx);
            }
            Ok(Err(MySqlSessionError::NeedsConfirmation(statements))) => {
                self.status = "Waiting for confirmation".into();
                if let Some(query) = &mut self.query {
                    query.confirm = Some((sql, statements));
                }
            }
            Ok(Err(MySqlSessionError::Cancelled)) => self.status = "Cancelled".into(),
            Ok(Err(error)) => {
                self.status = "Failed".into();
                self.error = Some(error.to_string());
            }
            Err(_) => {
                self.status = "Failed".into();
                self.error = Some("Request task ended unexpectedly".into());
            }
        }
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.running.is_none() || self.cancel.is_some() {
            return;
        }
        let (Some(session), Some(id)) = (self.session.clone(), self.request) else {
            return;
        };
        self.status = "Cancelling…".into();
        let host = self.host.clone();
        let task = self
            .host
            .runtime
            .spawn(async move { host.backend.cancel_mysql_query(&session, id).await });
        self.cancel = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.cancel = None;
                match result {
                    // It never ran and never will: stop waiting for it.
                    Ok(Ok(MySqlCancel::Withdrawn)) if this.request == Some(id) => {
                        this.running = None;
                        this.request = None;
                        this.status = "Cancelled".into();
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) => this.error = Some(format!("Cancel failed: {error}")),
                    Err(_) => {
                        this.error = Some("Cancel failed: cancel task ended unexpectedly".into())
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Clears a query tab's result, status and error. A running query is
    /// left alone, since its result would refill the grid; data, structure
    /// and definition tabs have no results to clear.
    pub fn clear_results(&mut self, cx: &mut Context<Self>) {
        if self.query.is_none() || self.running.is_some() {
            return;
        }
        self.grid.update(cx, |grid, cx| grid.begin(cx));
        self.has_result = false;
        self.error = None;
        self.status.clear();
        cx.notify();
    }

    fn show(&mut self, result: &MySqlResult, cx: &mut Context<Self>) {
        self.has_result = true;
        self.grid.update(cx, |grid, cx| {
            grid.begin(cx);
            for event in grid_events(result) {
                grid.consume(event, cx);
            }
        });
    }

    fn load_page(&mut self, step: Step, cx: &mut Context<Self>) {
        if self.changes.busy(cx) {
            return;
        }
        let DocKind::Data(object) = &self.kind else {
            return;
        };
        if self.running.is_some() {
            return;
        }
        let order = match &step {
            Step::Sort(column) => crate::grid::next_order(self.order.as_ref(), column),
            _ => self.order.clone(),
        };
        let offset = match step {
            Step::Sort(_) => 0,
            Step::Reload => self.offset,
            Step::Next => match self.next_offset {
                Some(offset) => offset,
                None => return,
            },
            Step::Previous => self.history.last().copied().unwrap_or(0),
        };
        self.changes.detach(cx);
        let (database, table) = (object.database.clone(), object.name.clone());
        let Some(session) = self.session() else {
            cx.notify();
            return;
        };
        self.error = None;
        self.status = "Loading…".into();
        let id = session.request_id();
        self.request = Some(id);
        let requested = order.clone();
        let task = self.host.runtime.spawn(async move {
            let epoch = session.data_epoch();
            let page = session
                .browse_sorted(database, table, offset, PAGE_ROWS, requested, id)
                .await?;
            Ok::<_, MySqlSessionError>((page, Driver::MySql(session, epoch)))
        });
        self.running = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.running = None;
                this.request = None;
                match result {
                    Ok(Ok((page, driver))) => {
                        cx.emit(DocEvent::Latency(page.runtime_ms));
                        match step {
                            Step::Sort(_) => this.history.clear(),
                            Step::Next => this.history.push(this.offset),
                            Step::Previous => {
                                this.history.pop();
                            }
                            Step::Reload => {}
                        }
                        this.offset = offset;
                        this.rows = page.rows.len();
                        this.next_offset = next_offset(offset, &page);
                        this.status = page_label(offset, &page);
                        this.show(&page, cx);
                        this.order = order.clone();
                        this.grid.update(cx, |grid, cx| {
                            grid.show_order(order, cx);
                            grid.table_reader = Some(driver.clone());
                        });
                        if page.truncated_cells == 0 && !page.truncated {
                            this.changes
                                .bind(driver, &page.columns, page.rows.len(), cx);
                        }
                    }
                    Ok(Err(MySqlSessionError::Cancelled)) => this.status = "Cancelled".into(),
                    Ok(Err(error)) => {
                        this.status = "Failed".into();
                        this.error = Some(error.to_string());
                    }
                    Err(_) => this.error = Some("Request task ended unexpectedly".into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Structure (tables and views) and the `SHOW CREATE` text. `force`
    /// reloads values that already loaded.
    fn load_details(&mut self, force: bool, cx: &mut Context<Self>) {
        let (object, with_structure) = match &self.kind {
            DocKind::Structure(object) => (object.clone(), true),
            DocKind::Definition(object) => (object.clone(), false),
            _ => return,
        };
        fn pending<T>(force: bool, load: &Load<T>) -> bool {
            force || matches!(load, Load::Idle | Load::Failed(_))
        }
        let want_structure = with_structure && pending(force, &self.structure);
        let want_definition = pending(force, &self.definition);
        if !want_structure && !want_definition {
            return;
        }
        let Some(session) = self.session() else {
            cx.notify();
            return;
        };
        self.error = None;
        // Finished loads are dropped so the list stays bounded.
        self.loads.retain(|task| !task.is_ready());
        if want_structure {
            self.structure = Load::Loading;
            let session = session.clone();
            let (database, table) = (object.database.clone(), object.name.clone());
            let task = self
                .host
                .runtime
                .spawn(async move { session.structure(database, table).await });
            self.loads.push(cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    this.structure = match result {
                        Ok(Ok(structure)) => Load::Ready(structure_tables(&structure)),
                        Ok(Err(error)) => Load::Failed(error.to_string()),
                        Err(_) => Load::Failed("Request task ended unexpectedly".into()),
                    };
                    cx.notify();
                })
                .ok();
            }));
        }
        if want_definition {
            self.definition = Load::Loading;
            let task = self.host.runtime.spawn(async move {
                session
                    .definition(object.database, object.kind, object.name)
                    .await
            });
            self.loads.push(cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    this.definition = match result {
                        Ok(Ok(text)) => Load::Ready(text.into()),
                        Ok(Err(error)) => Load::Failed(error.to_string()),
                        Err(_) => Load::Failed("Request task ended unexpectedly".into()),
                    };
                    cx.notify();
                })
                .ok();
            }));
        }
        cx.notify();
    }

    /// Opens the structure draft editor (Plan 033) in place of the
    /// read-only structure. The draft is kept in memory only. Base tables
    /// only: a view's structure is its query.
    fn edit_structure(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let DocKind::Structure(object) = &self.kind else {
            return;
        };
        if !structure_editable(object) {
            return;
        }
        let request = SchemaEditRequest::new(object.database.clone(), object.name.clone());
        if let Some(view) = &self.schema_edit {
            view.update(cx, |view, cx| view.resume(cx));
        } else {
            let Some(session) = self.session() else {
                cx.notify();
                return;
            };
            let connection = session.connection_id().to_owned();
            let host = self.host.clone();
            let view = cx.new(|cx| {
                SchemaEditView::new(
                    host,
                    Channel::Direct(Some(SchemaEditSource::MySql(session))),
                    connection,
                    request,
                    false,
                    Rc::new(Cell::new(0)),
                    None,
                    false,
                    cx,
                )
            });
            self._schema_edit_events = Some(cx.subscribe_in(
                &view,
                window,
                |this, _, event: &SchemaEditEvent, window, cx| {
                    match event {
                        SchemaEditEvent::Close => {
                            this.editing = false;
                            window.focus(&this.focus, cx);
                        }
                        SchemaEditEvent::StructureChanged => this.load_details(true, cx),
                        _ => {}
                    }
                    cx.notify();
                },
            ));
            self.schema_edit = Some(view);
        }
        self.editing = true;
        cx.notify();
    }

    fn button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        icon: Option<&'static str>,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        Self::bind(
            ui::tool_button(id, label, icon, enabled, false),
            enabled,
            cx,
            action,
        )
    }

    /// Routes clicks on an enabled control to `action`.
    fn bind(
        control: gpui::Stateful<gpui::Div>,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        control.when(enabled, |control| {
            control.on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
        })
    }

    /// The Data | Structure switch; the other side opens its own document.
    fn switch(&self, object: ObjectRef, cx: &mut Context<Self>) -> gpui::Div {
        let structure = matches!(self.kind, DocKind::Structure(_));
        ui::view_switch(
            "mysql-view",
            structure,
            cx.listener(move |_, _, _, cx| {
                cx.emit(if structure {
                    DocEvent::Data(object.clone())
                } else {
                    DocEvent::Structure(object.clone())
                })
            }),
        )
    }

    fn crumbs(&self) -> Option<impl IntoElement + use<>> {
        let object = match &self.kind {
            DocKind::Query => return None,
            DocKind::Data(object) | DocKind::Structure(object) | DocKind::Definition(object) => {
                object
            }
        };
        Some(
            div()
                .flex()
                .items_center()
                .gap(px(style::S3))
                .child(ui::crumbs(
                    format!("{}.", object.database),
                    object.name.clone(),
                ))
                .child(ui::badge(super::kind_label(object.kind))),
        )
    }

    fn toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let connected = self.session.is_some();
        let running = self.running.is_some();
        let mut bar = ui::toolbar();
        match self.kind.clone() {
            DocKind::Query => {
                bar = bar
                    .child(Self::bind(
                        ui::tool_button_accent(
                            "mysql-run",
                            "Run",
                            Some("⌘↵"),
                            connected && !running,
                        ),
                        connected && !running,
                        cx,
                        |this, _, cx| this.run(false, false, cx),
                    ))
                    .child(self.button(
                        "mysql-stop",
                        "Stop",
                        Some("icons/stop.svg"),
                        running && self.cancel.is_none(),
                        cx,
                        |this, _, cx| this.stop(cx),
                    ))
                    .child(self.button(
                        "mysql-tools",
                        "Server tools",
                        None,
                        connected && !running,
                        cx,
                        |this, _, cx| {
                            this.tools_visible = !this.tools_visible;
                            cx.notify();
                        },
                    ))
                    .child(ui::separator());
                let database = self
                    .query
                    .as_ref()
                    .and_then(|query| query.database.clone())
                    .unwrap_or_else(|| "no database".into());
                bar = bar.child(self.button(
                    "mysql-database",
                    format!("Database: {database}"),
                    Some("icons/database_zap.svg"),
                    !running,
                    cx,
                    |this, _, cx| {
                        if let Some(query) = &mut this.query {
                            query.picking = !query.picking;
                        }
                        cx.notify();
                    },
                ));
            }
            DocKind::Data(object) => {
                let idle = connected && !running && !self.changes.busy(cx);
                bar = ui::toolbar_strip()
                    .child(self.switch(object, cx))
                    .child(ui::separator())
                    .children(self.crumbs())
                    .child(ui::grow())
                    .child(Self::bind(
                        ui::icon_button(
                            "mysql-previous",
                            "Previous page",
                            "icons/chevron_left.svg",
                            idle && !self.history.is_empty(),
                        ),
                        idle && !self.history.is_empty(),
                        cx,
                        |this, _, cx| this.load_page(Step::Previous, cx),
                    ))
                    .child(ui::range_status(
                        "mysql-range",
                        self.has_result.then_some((self.offset, self.rows)),
                    ))
                    .child(Self::bind(
                        ui::icon_button(
                            "mysql-next",
                            "Next page",
                            "icons/chevron_right.svg",
                            idle && self.next_offset.is_some(),
                        ),
                        idle && self.next_offset.is_some(),
                        cx,
                        |this, _, cx| this.load_page(Step::Next, cx),
                    ))
                    .child(Self::bind(
                        ui::icon_button("mysql-refresh", "Refresh", "icons/rotate_cw.svg", idle),
                        idle,
                        cx,
                        |this, _, cx| this.load_page(Step::Reload, cx),
                    ));
            }
            DocKind::Structure(object) => {
                let editable = structure_editable(&object);
                bar = ui::toolbar_strip()
                    .child(self.switch(object, cx))
                    .child(ui::separator())
                    .children(self.crumbs())
                    .child(ui::grow())
                    .when(editable, |bar| {
                        bar.child(Self::bind(
                            ui::tool_button(
                                "mysql-edit-structure",
                                "Edit structure",
                                Some("icons/pencil.svg"),
                                connected && !self.editing,
                                false,
                            ),
                            connected && !self.editing,
                            cx,
                            |this, window, cx| this.edit_structure(window, cx),
                        ))
                    })
                    .child(Self::bind(
                        ui::icon_button(
                            "mysql-refresh",
                            "Refresh",
                            "icons/rotate_cw.svg",
                            connected,
                        ),
                        connected,
                        cx,
                        |this, _, cx| this.load_details(true, cx),
                    ));
            }
            DocKind::Definition(_) => {
                let text = match &self.definition {
                    Load::Ready(text) => Some(text.clone()),
                    _ => None,
                };
                bar = bar
                    .children(self.crumbs())
                    .child(ui::separator())
                    .child(self.button(
                        "mysql-refresh",
                        "Refresh",
                        Some("icons/rotate_cw.svg"),
                        connected,
                        cx,
                        |this, _, cx| this.load_details(true, cx),
                    ))
                    .child(self.button(
                        "mysql-copy",
                        "Copy",
                        Some("icons/copy.svg"),
                        text.is_some(),
                        cx,
                        move |_, _, cx| {
                            if let Some(text) = &text {
                                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                            }
                        },
                    ));
            }
        }
        bar
    }

    fn picker(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let query = self.query.as_ref().filter(|query| query.picking)?;
        let current = query.database.clone();
        Some(
            div()
                .id("mysql-database-picker")
                .role(Role::List)
                .aria_label("Databases")
                .flex_none()
                .max_h(px(PICKER_HEIGHT))
                .overflow_y_scroll()
                .mx(px(style::INSET_BAR))
                .my(px(style::S2))
                .py(px(style::S2))
                .rounded(px(style::R_MD))
                .border_1()
                .border_color(style::line())
                .bg(style::panel())
                .flex()
                .flex_col()
                .when(query.databases.is_empty(), |list| {
                    list.child(
                        div()
                            .px(px(style::S4))
                            .h(px(style::ROW))
                            .flex()
                            .items_center()
                            .text_color(style::dim())
                            .child("Databases appear after the tree loads"),
                    )
                })
                .children(query.databases.iter().enumerate().map(|(index, name)| {
                    let selected = current.as_ref() == Some(name);
                    let pick = name.clone();
                    ui::list_row(("mysql-database-option", index), selected, true)
                        .role(Role::ListItem)
                        .aria_label(name.clone())
                        .aria_selected(selected)
                        .font_family(style::MONO)
                        .text_size(px(style::FONT_DATA))
                        .child(ui::row_label(name.clone()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(query) = &mut this.query {
                                query.database = Some(pick.clone());
                                query.picking = false;
                            }
                            cx.notify();
                        }))
                })),
        )
    }

    fn confirmation(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let (_, statements) = self.query.as_ref()?.confirm.as_ref()?;
        Some(
            div()
                .id("mysql-confirm")
                .role(Role::Alert)
                .aria_label(confirmation_text(statements))
                .flex_none()
                .mx(px(style::INSET_BAR))
                .my(px(style::S2))
                .px(px(style::S4))
                .py(px(style::S3))
                .flex()
                .items_center()
                .gap(px(style::S4))
                .rounded(px(style::R_MD))
                .border_1()
                .border_color(style::warn())
                .bg(style::warn_fill())
                .text_color(style::text())
                .child(div().flex_1().child(confirmation_text(statements)))
                .child(
                    ui::button("mysql-confirm-run", "Run anyway", ui::Variant::Danger, true)
                        .on_click(cx.listener(|this, _, _, cx| this.run(true, false, cx))),
                )
                .child(
                    ui::button("mysql-confirm-cancel", "Cancel", ui::Variant::Ghost, true)
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(query) = &mut this.query {
                                query.confirm = None;
                            }
                            this.status = "Not run".into();
                            cx.notify();
                        })),
                ),
        )
    }

    fn details(&self) -> impl IntoElement + use<> {
        let body = div()
            .id("mysql-details")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();
        if matches!(self.kind, DocKind::Structure(_)) {
            let structure = match &self.structure {
                Load::Ready(tables) => structure_table::sections(
                    "mysql-structure",
                    "Table structure, read only",
                    tables,
                ),
                Load::Failed(error) => {
                    inset(ui::error_banner("mysql-structure-error", error.clone()))
                }
                Load::Loading => inset(note("Loading structure…")),
                Load::Idle => inset(note("Connect to load the structure")),
            };
            let definition = match &self.definition {
                Load::Ready(text) => {
                    structure_table::definition("mysql-definition", "Definition", text.clone())
                        .into_any_element()
                }
                _ => inset(self.definition_state()),
            };
            return body.child(structure).child(definition);
        }
        let definition = match &self.definition {
            Load::Ready(text) => div()
                .p(px(style::S4))
                .rounded(px(style::R_MD))
                .border_1()
                .border_color(style::line_soft())
                .font_family(style::MONO)
                .text_size(px(style::FONT_DATA))
                .text_color(style::text())
                .whitespace_normal()
                .child(text.clone())
                .into_any_element(),
            _ => self.definition_state(),
        };
        body.p(px(style::INSET_CONTENT))
            .gap(px(style::S5))
            .child(ui::heading("Definition"))
            .child(definition)
    }

    /// The definition while it is not ready.
    fn definition_state(&self) -> gpui::AnyElement {
        match &self.definition {
            Load::Failed(error) => {
                ui::error_banner("mysql-definition-error", error.clone()).into_any_element()
            }
            Load::Loading => note("Loading definition…").into_any_element(),
            Load::Idle | Load::Ready(_) => {
                note("Connect to load the definition").into_any_element()
            }
        }
    }
}

/// A Structure page state, inset like the section tables.
fn inset(child: impl IntoElement) -> gpui::AnyElement {
    div()
        .px(px(structure_table::INSET))
        .py(px(style::S4))
        .child(child)
        .into_any_element()
}

fn note(text: &'static str) -> impl IntoElement {
    div().text_color(style::dim()).child(text)
}

/// Least height of the query editor pane.
const EDITOR_MIN_HEIGHT: f32 = 80.;
/// Most height the inline database picker takes before it scrolls.
const PICKER_HEIGHT: f32 = 180.;

const INDEXES: &[ColumnSpec] = &[
    fill("Name", 160.),
    mono(fill("Columns", 160.)),
    fixed("Method", 80.),
    fixed("Attributes", 180.),
];
const FOREIGN_KEYS: &[ColumnSpec] = &[
    fill("Name", 160.),
    mono(fill("Columns", 120.)),
    mono(fill("References", 180.)),
    fixed("On update", 100.),
    fixed("On delete", 100.),
];
const CONSTRAINTS: &[ColumnSpec] = &[
    fill("Name", 160.),
    fixed("Kind", 100.),
    mono(fill("Definition", 220.)),
];

/// The Structure page's section tables, in the PostgreSQL page's order.
pub fn structure_tables(structure: &MySqlStructure) -> Vec<SectionTable> {
    let composite = structure.primary_key.len() > 1;
    let columns = structure
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let key = structure
                .primary_key
                .iter()
                .position(|name| *name == column.name)
                .map(|position| key_tag(position + 1, composite))
                .or_else(|| column.primary_key.then(|| key_tag(1, false)));
            let foreign = structure
                .foreign_keys
                .iter()
                .any(|key| key.columns.contains(&column.name));
            let unique = structure.indexes.iter().any(|index| {
                index.unique && !index.primary && index.columns == [column.name.as_str()]
            });
            vec![
                ordinal(index),
                text(clip(&column.name)),
                text(clip(&column.data_type)),
                optional(&column.default_value),
                nullable(column.nullable),
                tags([
                    key,
                    foreign.then(|| tag("FK", Tone::Key)),
                    unique.then(|| tag("unique", Tone::Key)),
                    column.generated.as_ref().map(|kind| {
                        tag(&format!("generated {}", kind.to_lowercase()), Tone::Plain)
                    }),
                ]),
            ]
        })
        .collect();
    let indexes = structure
        .indexes
        .iter()
        .map(|index| {
            vec![
                text(clip(&index.name)),
                text(clip(&index.columns.join(", "))),
                index
                    .method
                    .as_deref()
                    .map_or_else(|| faint("—"), |method| text(clip(method))),
                tags([
                    index.primary.then(|| tag("primary", Tone::Key)),
                    (index.unique && !index.primary).then(|| tag("unique", Tone::Key)),
                ]),
            ]
        })
        .collect();
    let foreign_keys = structure
        .foreign_keys
        .iter()
        .map(|key| {
            vec![
                text(clip(&key.name)),
                text(clip(&key.columns.join(", "))),
                text(clip(&format!(
                    "{}.{} ({})",
                    key.referenced_schema,
                    key.referenced_table,
                    key.referenced_columns.join(", ")
                ))),
                rule(key.on_update.as_deref()),
                rule(key.on_delete.as_deref()),
            ]
        })
        .collect();
    let constraints = structure
        .constraints
        .iter()
        .map(|constraint| {
            vec![
                text(clip(&constraint.name)),
                text(clip(&constraint.kind)),
                text(clip(&constraint.definition)),
            ]
        })
        .collect();
    vec![
        SectionTable::new("Columns", KEYED_COLUMNS, columns, "No columns"),
        SectionTable::new("Indexes", INDEXES, indexes, "No indexes"),
        SectionTable::new(
            "Foreign keys",
            FOREIGN_KEYS,
            foreign_keys,
            "No foreign keys",
        ),
        SectionTable::new(
            "Constraints",
            CONSTRAINTS,
            constraints,
            "No check constraints",
        ),
    ]
}

/// MySQL's default (`NO ACTION`, `RESTRICT` or unreported) is faint.
fn rule(rule: Option<&str>) -> Shown {
    let rule = rule.unwrap_or("NO ACTION");
    referential(rule, matches!(rule, "NO ACTION" | "RESTRICT"))
}

/// The grid's event stream for one finished result.
pub fn grid_events(result: &MySqlResult) -> Vec<QueryEvent> {
    if result.columns.is_empty() {
        return Vec::new();
    }
    vec![
        QueryEvent::ResultSetStarted {
            result_set_index: 0,
            columns: result.columns.iter().cloned().map(Some).collect(),
        },
        QueryEvent::RowBatch {
            result_set_index: 0,
            rows: result.rows.clone(),
        },
        QueryEvent::ResultSetCompleted {
            result_set_index: 0,
            row_count: result.total_rows,
            partial: result.truncated,
            limit: None,
        },
    ]
}

pub fn result_summary(result: &MySqlResult) -> String {
    let mut parts = Vec::new();
    if result.columns.is_empty() {
        parts.push(format!(
            "{} row{} affected",
            result.rows_affected,
            if result.rows_affected == 1 { "" } else { "s" }
        ));
    } else if result.truncated {
        parts.push(format!(
            "showing {} of {} rows",
            result.rows.len(),
            result.total_rows
        ));
    } else {
        parts.push(format!(
            "{} row{}",
            result.total_rows,
            if result.total_rows == 1 { "" } else { "s" }
        ));
    }
    if result.truncated_cells > 0 {
        parts.push(format!("{} long values shortened", result.truncated_cells));
    }
    if result.result_sets > 1 {
        parts.push(format!(
            "{} statements, last result shown",
            result.result_sets
        ));
    }
    parts.push(format!("{} ms", result.runtime_ms));
    parts.join(" · ")
}

pub fn page_label(offset: u64, page: &MySqlResult) -> String {
    let shown = page.rows.len() as u64;
    let range = if shown == 0 {
        "no rows".to_owned()
    } else {
        format!("rows {}–{}", offset + 1, offset + shown)
    };
    let mut label = format!(
        "{range}{} · {} ms",
        if page.has_more {
            ", more available"
        } else {
            ""
        },
        page.runtime_ms
    );
    if page.truncated {
        label.push_str(" · page cut by the size limit");
    }
    if page.approximate {
        label.push_str(" · approximate order (no unique key)");
    }
    label
}

/// Where the next page starts: after the rows actually shown, since the
/// size limit can keep fewer than a full page. `None` when there is no next
/// page or no progress is possible.
pub fn next_offset(offset: u64, page: &MySqlResult) -> Option<u64> {
    let shown = page.rows.len() as u64;
    (page.has_more && shown > 0).then_some(offset + shown)
}

/// The editor's selection, else the statement at the cursor; with `script`
/// the whole text.
fn selected_sql(
    editor: &Entity<Editor>,
    script: bool,
    cx: &mut gpui::App,
) -> Result<String, String> {
    editor.update(cx, |editor, cx| {
        let selection = editor
            .selections
            .newest::<MultiBufferOffset>(&editor.display_snapshot(cx));
        let text = editor.text(cx);
        match statements::select(&text, selection.start.0..selection.end.0, script) {
            Some(range) => Ok(text[range].to_owned()),
            None if statements::split(&text).is_empty() => Err("Nothing to run".into()),
            None => Err("No SQL statement at the cursor".into()),
        }
    })
}

pub fn confirmation_text(statements: &[StatementClassSummary]) -> String {
    let writes = statements
        .iter()
        .filter(|statement| {
            !matches!(
                statement.class,
                dbunk_lib::backend::StatementClassKind::Read
            )
        })
        .count();
    format!(
        "This connection's safety policy requires confirmation for {writes} statement{} that may change data or schema.",
        if writes == 1 { "" } else { "s" }
    )
}

impl Render for MySqlDocument {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar = self.toolbar(cx);
        let picker = self.picker(cx);
        let confirmation = self.confirmation(cx);
        let body = match &self.kind {
            DocKind::Query => {
                let editor = self
                    .query
                    .as_ref()
                    .map(|query| query.accessible.clone())
                    .expect("query documents own an editor");
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(gpui::relative(0.4))
                            .min_h(px(EDITOR_MIN_HEIGHT))
                            .flex_none()
                            .p(px(style::S3))
                            .border_b_1()
                            .border_color(style::line_soft())
                            .font_family(style::MONO)
                            .text_size(px(style::FONT_DATA))
                            .child(editor),
                    )
                    .child(self.result_area())
                    .into_any_element()
            }
            DocKind::Data(_) => self.result_area().into_any_element(),
            DocKind::Structure(_) if self.editing && self.schema_edit.is_some() => self
                .schema_edit
                .clone()
                .map(|view| div().flex_1().min_h_0().child(view).into_any_element())
                .unwrap_or_else(|| div().into_any_element()),
            DocKind::Structure(_) | DocKind::Definition(_) => self.details().into_any_element(),
        };
        div()
            .id("mysql-document")
            .key_context("MySqlDocument")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .on_action(cx.listener(|this, _: &RunStatement, _, cx| this.run(false, false, cx)))
            .on_action(cx.listener(|this, _: &RunScript, _, cx| this.run(false, true, cx)))
            .on_action(cx.listener(|this, _: &StopQuery, _, cx| this.stop(cx)))
            .child(toolbar)
            .when(
                self.tools_visible && self.session.is_some() && self.running.is_none(),
                |root| {
                    root.child(crate::server_tools::menu(
                        "MySQL",
                        cx,
                        |this, title, sql, cx| {
                            this.tools_visible = false;
                            cx.emit(DocEvent::Tool(
                                title,
                                sql,
                                this.query.as_ref().and_then(|q| q.database.clone()),
                            ));
                            cx.notify();
                        },
                    ))
                },
            )
            .children(picker)
            .children(confirmation)
            .when_some(self.error.clone(), |root, error| {
                root.child(
                    ui::error_banner("mysql-document-error", error)
                        .flex_none()
                        .mx(px(style::S4))
                        .my(px(style::S3)),
                )
            })
            .children(self.changes.view())
            .child(body)
            .child(
                ui::status_line()
                    .id("mysql-document-status")
                    .role(Role::Status)
                    .aria_label(self.status.clone())
                    .child(self.status.clone())
                    .child(ui::grow())
                    .child(if self.session.is_some() {
                        "connected"
                    } else {
                        "not connected"
                    }),
            )
    }
}

impl MySqlDocument {
    fn result_area(&self) -> impl IntoElement + use<> {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when(self.has_result, |area| area.child(self.grid.clone()))
            .when(!self.has_result, |area| {
                area.items_center().justify_center().child(note(
                    if matches!(self.kind, DocKind::Query) {
                        "Run a statement with ⌘↵"
                    } else {
                        "Rows appear here"
                    },
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(columns: &[&str], rows: usize) -> MySqlResult {
        MySqlResult {
            columns: columns.iter().map(|c| (*c).to_owned()).collect(),
            rows: (0..rows).map(|i| vec![Some(i.to_string())]).collect(),
            total_rows: rows as u64,
            runtime_ms: 4,
            result_sets: 1,
            ..Default::default()
        }
    }

    #[test]
    fn summaries_name_rows_writes_cuts_and_scripts() {
        assert_eq!(result_summary(&result(&["a"], 1)), "1 row · 4 ms");
        let mut cut = result(&["a"], 1000);
        cut.total_rows = 25_000;
        cut.truncated = true;
        cut.truncated_cells = 2;
        assert_eq!(
            result_summary(&cut),
            "showing 1000 of 25000 rows · 2 long values shortened · 4 ms"
        );
        let mut write = result(&[], 0);
        write.rows_affected = 3;
        write.result_sets = 2;
        assert_eq!(
            result_summary(&write),
            "3 rows affected · 2 statements, last result shown · 4 ms"
        );
    }

    #[test]
    fn grid_events_carry_nulls_and_partial_results() {
        assert!(grid_events(&result(&[], 0)).is_empty());
        let mut value = result(&["a", "b"], 0);
        value.rows = vec![vec![Some("1".into()), None]];
        value.total_rows = 9;
        value.truncated = true;
        let events = grid_events(&value);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[1],
            QueryEvent::RowBatch { rows, .. } if rows[0][1].is_none()
        ));
        assert!(matches!(
            events[2],
            QueryEvent::ResultSetCompleted {
                row_count: 9,
                partial: true,
                ..
            }
        ));
    }

    #[test]
    fn page_labels_are_one_based_and_flag_more_rows() {
        let mut page = result(&["a"], 200);
        page.has_more = true;
        assert_eq!(
            page_label(400, &page),
            "rows 401–600, more available · 4 ms"
        );
        assert_eq!(page_label(0, &result(&["a"], 0)), "no rows · 4 ms");
        let mut loose = result(&["a"], 2);
        loose.approximate = true;
        assert_eq!(
            page_label(0, &loose),
            "rows 1–2 · 4 ms · approximate order (no unique key)"
        );
    }

    #[test]
    fn the_next_page_starts_after_the_rows_actually_kept() {
        let mut full = result(&["a"], 200);
        full.has_more = true;
        assert_eq!(next_offset(400, &full), Some(600));
        // The 16 MiB budget kept 37 rows: the next page starts at row 38.
        let mut cut = result(&["a"], 37);
        cut.has_more = true;
        cut.truncated = true;
        assert_eq!(next_offset(0, &cut), Some(37));
        assert_eq!(next_offset(0, &result(&["a"], 12)), None);
        // Nothing kept: paging cannot progress, so there is no next page.
        let mut empty = result(&["a"], 0);
        empty.has_more = true;
        assert_eq!(next_offset(0, &empty), None);
    }

    #[test]
    fn structure_tables_tag_keys_and_keep_one_cell_per_column() {
        use dbunk_lib::backend::mysql_sessions::{MySqlColumn, MySqlForeignKey, MySqlIndex};
        let column = |name: &str, primary_key: bool| MySqlColumn {
            name: name.into(),
            data_type: "int".into(),
            nullable: !primary_key,
            default_value: None,
            primary_key,
            generated: None,
        };
        let mut generated = column("total", false);
        generated.generated = Some("STORED".into());
        generated.default_value = Some(String::new());
        let structure = MySqlStructure {
            columns: vec![column("org", true), column("id", true), generated],
            primary_key: vec!["org".into(), "id".into()],
            indexes: vec![MySqlIndex {
                name: "total_key".into(),
                columns: vec!["total".into()],
                unique: true,
                primary: false,
                method: Some("BTREE".into()),
            }],
            foreign_keys: vec![MySqlForeignKey {
                name: "org_fk".into(),
                columns: vec!["org".into()],
                referenced_schema: "app".into(),
                referenced_table: "orgs".into(),
                referenced_columns: vec!["id".into()],
                on_update: Some("RESTRICT".into()),
                on_delete: Some("CASCADE".into()),
            }],
            constraints: Vec::new(),
        };
        let tables = structure_tables(&structure);
        let keys = |row: usize| match &tables[0].rows()[row][5] {
            Shown::Tags(tags) => tags.iter().map(|t| t.text.clone()).collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        assert_eq!(keys(0), ["PK 1", "FK"]);
        assert_eq!(keys(1), ["PK 2"]);
        assert_eq!(keys(2), ["unique", "generated stored"]);
        assert_eq!(tables[0].rows()[2][3], Shown::Faint("''".into()));
        assert_eq!(tables[0].rows()[0][4], Shown::Text("NOT NULL".into()));
        let fk = &tables[2].rows()[0];
        assert_eq!(fk[2], Shown::Text("app.orgs (id)".into()));
        assert_eq!(fk[3], Shown::Faint("RESTRICT".into()));
        assert_eq!(fk[4], Shown::Text("CASCADE".into()));
        assert!(tables[3].rows().is_empty());
    }

    #[test]
    fn confirmation_counts_only_statements_that_may_write() {
        use dbunk_lib::backend::StatementClassKind;
        let summary = |class| StatementClassSummary {
            index: 0,
            class,
            unbounded: false,
            destructive: false,
        };
        assert_eq!(
            confirmation_text(&[
                summary(StatementClassKind::Read),
                summary(StatementClassKind::Dml)
            ]),
            "This connection's safety policy requires confirmation for 1 statement that may change data or schema."
        );
    }
}
