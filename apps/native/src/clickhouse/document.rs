//! One ClickHouse document: a query tab, a table's data, or its structure.
//! Each document owns at most one request at a time; replacing, cancelling or
//! closing aborts it. Results are bounded by the backend and shown in the
//! shared grid. SQL Server and Cassandra base tables allow reviewed cell edits. Documents are not persisted across launches.
use crate::grid_changes_view::{Binding, Driver};
mod encrypted;
mod schema;
mod tools;
use super::{
    document_model::{self, PAGE_ROWS, Paging},
    driver::{Approval, TabularSession},
    sessions::{ClickHouseSessions, SessionsChanged},
    tree_model::ObjectKind,
};
use crate::{
    accessible_editor::AccessibleEditor,
    controller::Host,
    document_view::ConnectionPhase,
    grid::{GridEvent, ResultGrid},
    sql, structure_table, style, ui,
    workbench::{RunStatement, StopQuery},
};
use dbunk_lib::backend::{
    clickhouse::{ClickHouseError, ClickHouseErrorKind, ClickHouseRows, StatementClassSummary},
    remote::QueryOutcome,
    select_sql_range,
};
use editor::Editor;
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Role, SharedString, Subscription, Task,
    Window, div, prelude::*, px,
};
use language::Buffer;
use multi_buffer::MultiBufferOffset;
use std::{cell::Cell, rc::Rc, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Query,
    Data {
        database: String,
        name: String,
        kind: ObjectKind,
    },
    Structure {
        database: String,
        name: String,
        kind: ObjectKind,
    },
}

impl Mode {
    /// The object a data or structure document shows.
    pub fn object(&self) -> Option<(&str, &str, ObjectKind)> {
        match self {
            Self::Query => None,
            Self::Data {
                database,
                name,
                kind,
            }
            | Self::Structure {
                database,
                name,
                kind,
            } => Some((database, name, *kind)),
        }
    }
}

pub enum DocumentEvent {
    Draft(String),
    Tool(&'static str, &'static str),
    /// Open the other view (data ↔ structure) of this document's object.
    Open {
        structure: bool,
    },
    /// A statement completed in this many milliseconds.
    Latency(u64),
}

struct Run {
    /// Every run (query, data page, structure) carries a query id so a stop,
    /// close or session end can `KILL` it on the server.
    query_id: String,
    session: TabularSession,
    abort: tokio::task::AbortHandle,
    _task: Task<()>,
}

/// A statement waiting for the user's explicit confirmation.
struct Confirmation {
    approval: Approval,
    session: TabularSession,
    sql: String,
    statements: Vec<StatementClassSummary>,
}

/// A loaded structure, kept only as what the page shows.
struct StructurePage {
    tables: Vec<structure_table::SectionTable>,
    ddl: SharedString,
}

pub struct ClickHouseDocument {
    host: Arc<Host>,
    sessions: Entity<ClickHouseSessions>,
    connection: String,
    mode: Mode,
    editor: Option<(Entity<Editor>, Entity<AccessibleEditor>)>,
    encrypted: Option<encrypted::Input>,
    grid: Entity<ResultGrid>,
    engine: &'static str,
    results: Vec<(String, Rc<dbunk_lib::backend::data::BrowseTableResult>)>,
    result_index: usize,
    changes: Binding,
    ddl: Option<schema::Ddl>,
    page_data: Option<Rc<dbunk_lib::backend::data::BrowseTableResult>>,

    tools_visible: bool,
    paging: Paging,
    /// Rows the shown page kept; `None` before the first page.
    rows: Option<usize>,
    has_more: bool,
    structure: Option<StructurePage>,
    /// The session the last data/structure load used. A different session
    /// (a reconnect) loads again; the same one never reloads on its own.
    attempted: Option<TabularSession>,
    run: Option<Run>,
    next_request: u64,
    confirmation: Option<Confirmation>,
    status: String,
    error: Option<String>,
    error_seq: u64,
    focus: FocusHandle,
    _grid_events: Subscription,
    _sessions: Subscription,
}
impl EventEmitter<DocumentEvent> for ClickHouseDocument {}

impl Drop for ClickHouseDocument {
    fn drop(&mut self) {
        // Server-side cancellation is best effort and driver-dependent.
        self.stop_run(true);
    }
}

impl ClickHouseDocument {
    pub fn new(
        host: Arc<Host>,
        sessions: Entity<ClickHouseSessions>,
        connection: String,
        mode: Mode,
        budget: Rc<Cell<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let engine = sessions.read(cx).engine;
        let editor = (mode == Mode::Query).then(|| {
            let language = sql::language(cx).expect("SQL grammar");
            let buffer = cx.new(|cx| {
                let mut buffer = Buffer::local("", cx);
                buffer.set_language(Some(language), cx);
                buffer
            });
            let editor = cx.new(|cx| {
                let mut editor = Editor::for_buffer(buffer, None, window, cx);
                editor.set_placeholder_text("SELECT … (one statement per run)", window, cx);
                editor
            });
            let accessible = cx.new(|cx| {
                AccessibleEditor::new(editor.clone(), format!("{engine} query editor"), cx)
            });
            (editor, accessible)
        });
        let grid = cx.new(|cx| match mode.object() {
            Some((database, name, _)) => ResultGrid::new_table(database.into(), name.into(), cx),
            None => ResultGrid::new(cx),
        });
        grid.update(cx, |grid, _| {
            grid.set_inspection_budget(budget);
            grid.set_export_host(host.clone());
            grid.view_only = mode
                .object()
                .is_none_or(|(_, _, kind)| kind != ObjectKind::Table);
        });
        let changes = match mode.object() {
            Some((namespace, table, ObjectKind::Table)) => {
                Binding::new(&host, &grid, namespace, table, window, cx, |this, cx| {
                    if this.engine == "Cassandra" {
                        this.paging = Paging::default();
                    }
                    this.load(cx);
                })
            }
            _ => Binding::default(),
        };
        let grid_events = cx.subscribe(&grid, |this, _, event: &GridEvent, cx| {
            if let GridEvent::Status(status) = event {
                this.status = status.to_string();
                cx.notify();
                return;
            }
            if this.run.is_some() || this.changes.busy(cx) {
                return;
            }
            if matches!(this.mode, Mode::Data { .. })
                && let Some(column) = this.grid.read(cx).header_column(event)
            {
                if this.engine == "Cassandra" {
                    this.status = "Sort within a partition using CQL WHERE and ORDER BY".into();
                    cx.notify();
                    return;
                }
                this.paging.sort_by(&column);
                this.load(cx);
            }
        });
        let session_events = cx.subscribe(&sessions, |this, _, _: &SessionsChanged, cx| {
            this.session_changed(cx);
        });
        let mut document = Self {
            host,
            sessions,
            connection,
            mode,
            editor,
            encrypted: None,
            grid,
            engine,
            results: Vec::new(),
            result_index: 0,
            changes,
            ddl: None,
            page_data: None,

            tools_visible: false,
            paging: Paging::default(),
            rows: None,
            has_more: false,
            structure: None,
            attempted: None,
            run: None,
            next_request: 0,
            confirmation: None,
            status: String::new(),
            error: None,
            error_seq: 0,
            focus: cx.focus_handle(),
            _grid_events: grid_events,
            _sessions: session_events,
        };
        document.status = match document.mode {
            Mode::Query if engine != "ClickHouse" => {
                "Cmd-Enter runs one statement or the selected batch".into()
            }
            Mode::Query => "Cmd-Enter runs the statement at the cursor".into(),
            _ => String::new(),
        };
        document.load(cx);
        document
    }

    pub fn mode(&self) -> &Mode {
        &self.mode
    }
    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn title(&self) -> String {
        match &self.mode {
            Mode::Query => format!("{} query", self.engine),
            Mode::Data { name, .. } => name.clone(),
            Mode::Structure { name, .. } => format!("{name} structure"),
        }
    }

    pub fn connection_phase(&self, cx: &gpui::App) -> ConnectionPhase {
        self.sessions.read(cx).phase(&self.connection)
    }

    pub fn focus_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match &self.editor {
            Some((editor, _)) => window.focus(&editor.focus_handle(cx), cx),
            None if matches!(self.mode, Mode::Data { .. }) => {
                window.focus(&self.grid.read(cx).pane_focus(cx), cx)
            }
            None => window.focus(&self.focus, cx),
        }
    }

    pub fn clear_results(&mut self, cx: &mut Context<Self>) {
        if self.mode == Mode::Query {
            self.results.clear();
            self.grid.update(cx, |grid, cx| grid.begin(cx));
            self.error = None;
            self.status.clear();
            cx.notify();
        }
    }

    /// Data and structure documents load once their session is open; a new
    /// session after a reconnect reloads them. Query documents never rerun.
    fn session_changed(&mut self, cx: &mut Context<Self>) {
        let phase = self.connection_phase(cx);
        if let Some(run) = &self.run
            && self
                .sessions
                .read(cx)
                .session(&self.connection)
                .is_none_or(|current| !current.same(&run.session))
        {
            // Best-effort KILL while the old session's route may still be
            // up; closing the session also kills what it still runs.
            self.stop_run(true);
            self.status = "Stopped: the session ended".into();
        }
        let current = self.sessions.read(cx).session(&self.connection);
        if self.encrypted.as_ref().is_some_and(|input| {
            phase != ConnectionPhase::Connected
                || current.as_ref().is_none_or(|s| !input.belongs_to(s))
        }) {
            self.encrypted = None;
            self.confirmation = None;
            self.status = "Session ended. Encrypted parameters cleared.".into();
        }
        if self
            .confirmation
            .as_ref()
            .is_some_and(|review| current.as_ref().is_none_or(|s| !s.same(&review.session)))
        {
            self.confirmation = None;
            self.status = "Session changed. Review the statement again.".into();
        }
        let fresh = match (&current, &self.attempted) {
            (Some(current), Some(attempted)) => !current.same(attempted),
            (Some(_), None) => true,
            (None, _) => false,
        };
        if phase != ConnectionPhase::Connected || fresh {
            self.changes.detach(cx);
            self.ddl = None;
        }
        if self.mode != Mode::Query
            && phase == ConnectionPhase::Connected
            && fresh
            && self.run.is_none()
        {
            if self.engine == "Cassandra" {
                self.paging = Paging::default();
                self.has_more = false;
            }
            self.load(cx);
        }
        cx.notify();
    }

    fn session(&mut self, cx: &mut Context<Self>) -> Option<TabularSession> {
        let session = self.sessions.read(cx).session(&self.connection);
        if session.is_none() {
            self.status = match self.connection_phase(cx) {
                ConnectionPhase::Connecting => "Connecting…".into(),
                _ => "Not connected. Connect from the sidebar to load.".into(),
            };
            cx.notify();
        }
        session
    }

    /// Aborts the current request. With `kill`, also sends the best-effort
    /// `KILL QUERY` for its id; the backend sends at most one per id, so an
    /// abort that already triggered one sends nothing more.
    fn stop_run(&mut self, kill: bool) {
        if let Some(run) = self.run.take() {
            run.abort.abort();
            if kill {
                let (session, query_id) = (run.session, run.query_id);
                self.host
                    .runtime
                    .spawn(async move { session.cancel(&query_id).await });
            }
        }
    }

    fn fail(&mut self, session: &TabularSession, error: ClickHouseError, cx: &mut Context<Self>) {
        if error.kind == ClickHouseErrorKind::Lost {
            let message = error.message.clone();
            let connection = self.connection.clone();
            self.sessions.update(cx, |sessions, cx| {
                sessions.lost(&connection, session, message, cx)
            });
        }
        self.error = Some(document_model::error_text(&error));
        self.error_seq += 1;
        self.status = "Failed".into();
    }

    /// (Re)loads a data page or the structure. Query documents run on demand.
    fn load(&mut self, cx: &mut Context<Self>) {
        if self.changes.busy(cx) || self.run.is_some() {
            return;
        }
        self.changes.detach(cx);
        let Some((database, name, _)) = self.mode.object() else {
            return;
        };
        let (database, name) = (database.to_owned(), name.to_owned());
        let Some(session) = self.session(cx) else {
            return;
        };
        self.stop_run(false);
        self.error = None;
        self.attempted = Some(session.clone());
        self.next_request += 1;
        let request = self.next_request;
        let reader = session.clone();
        let query_id = uuid::Uuid::new_v4().to_string();
        let id = query_id.clone();
        match self.mode {
            Mode::Data { .. } => {
                let paging = self.paging.clone();
                self.status = "Loading…".into();
                let read = self.host.runtime.spawn(async move {
                    let order = paging
                        .sort
                        .as_ref()
                        .map(|(column, desc)| (column.as_str(), *desc));
                    let epoch = reader.epoch();
                    let page = reader
                        .browse(&database, &name, order, paging.offset, PAGE_ROWS + 1, &id)
                        .await?;
                    Ok::<_, ClickHouseError>((page, epoch.filter(|e| Some(*e) == reader.epoch())))
                });
                let abort = read.abort_handle();
                let task = cx.spawn(async move |this, cx| {
                    let result = read.await;
                    this.update(cx, |this, cx| {
                        if this.next_request != request {
                            return;
                        }
                        let session = this.run.take().map(|run| run.session);
                        match (result, session) {
                            (Ok(Ok((rows, epoch))), Some(session)) => {
                                this.show_page(rows, request, cx);
                                if let Some(epoch) = epoch
                                    && let Some(page) = &this.page_data
                                {
                                    let driver = match session {
                                        TabularSession::Remote(remote) => {
                                            Driver::Remote(remote, epoch)
                                        }
                                        TabularSession::Http(ch) => Driver::ClickHouse(ch, epoch),
                                    };
                                    this.grid.update(cx, |grid, _| {
                                        grid.table_reader = Some(driver.clone())
                                    });
                                    if page.truncated_cells == 0 && page.omitted_rows == 0 {
                                        let columns = page
                                            .columns
                                            .iter()
                                            .map(|c| c.name.clone())
                                            .collect::<Vec<_>>();
                                        this.changes.bind(driver, &columns, page.rows.len(), cx);
                                    }
                                }
                            }
                            (Ok(Err(error)), Some(session)) => this.fail(&session, error, cx),
                            _ => this.status = "Stopped".into(),
                        }
                        cx.notify();
                    })
                    .ok();
                });
                self.run = Some(Run {
                    query_id,
                    session,
                    abort,
                    _task: task,
                });
            }
            Mode::Structure { .. } => {
                self.status = "Reading structure…".into();
                let read = self
                    .host
                    .runtime
                    .spawn(async move { reader.structure(&database, &name, &id).await });
                let abort = read.abort_handle();
                let task = cx.spawn(async move |this, cx| {
                    let result = read.await;
                    this.update(cx, |this, cx| {
                        if this.next_request != request {
                            return;
                        }
                        let session = this.run.take().map(|run| run.session);
                        match (result, session) {
                            (Ok(Ok(structure)), _) => {
                                this.status = format!(
                                    "{} columns · {}",
                                    structure.columns.len(),
                                    structure.engine
                                );
                                this.structure = Some(StructurePage {
                                    tables: document_model::structure_tables(
                                        &structure,
                                        this.engine,
                                    ),
                                    ddl: structure.ddl.into(),
                                });
                            }
                            (Ok(Err(error)), Some(session)) => this.fail(&session, error, cx),
                            _ => this.status = "Stopped".into(),
                        }
                        cx.notify();
                    })
                    .ok();
                });
                self.run = Some(Run {
                    query_id,
                    session,
                    abort,
                    _task: task,
                });
            }
            Mode::Query => {}
        }
        cx.notify();
    }

    fn show_page(&mut self, rows: ClickHouseRows, request: u64, cx: &mut Context<Self>) {
        let (rows, has_more) = document_model::take_page(rows);
        self.has_more = has_more;
        self.rows = Some(rows.rows.len());
        self.status =
            document_model::page_summary(&self.paging, rows.rows.len(), has_more, rows.runtime_ms);
        if rows.truncated.is_some() {
            self.status.push_str(" · Result limit reached");
        }
        if rows.approximate_order && self.engine != "ClickHouse" {
            self.status.push_str(" · Page order may change");
        } else if rows.approximate_order {
            self.status.push_str(document_model::APPROXIMATE_ORDER_NOTE);
        }
        let page = document_model::grid_page(
            rows,
            request,
            u32::try_from(self.paging.page()).ok(),
            has_more,
            String::new(),
        );
        let page = Rc::new(page);
        self.page_data = Some(page.clone());
        self.grid.update(cx, |grid, cx| {
            grid.table_page(page, cx);
            grid.show_order(self.paging.sort.clone(), cx);
        });
    }

    fn statement(&self, cx: &mut Context<Self>) -> Result<String, String> {
        let Some((editor, _)) = &self.editor else {
            return Err("Not a query document".into());
        };
        editor.update(cx, |editor, cx| {
            let selection = editor
                .selections
                .newest::<MultiBufferOffset>(&editor.display_snapshot(cx));
            let text = editor.text(cx);
            // Selecting a batch preserves T-SQL and CQL syntax verbatim.
            if self.engine != "ClickHouse" {
                if selection.start == selection.end {
                    return dbunk_lib::backend::remote::single_editor_statement(&text, self.engine)
                        .then_some(text)
                        .ok_or_else(|| "Select the exact statement or batch to run".into());
                }
                return text
                    .get(selection.start.0..selection.end.0)
                    .map(str::to_owned)
                    .ok_or_else(|| "Invalid query selection".into());
            }
            match select_sql_range(&text, &(selection.start.0..selection.end.0), false) {
                Ok(Some(range)) => Ok(text[range].to_owned()),
                Ok(None) => Err("No SQL statement at the cursor".into()),
                Err(_) => Err("SQL cannot be parsed; select the statement to run".into()),
            }
        })
    }

    fn run_statement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Query || self.run.is_some() {
            return;
        }
        if let Some(input) = &self.encrypted {
            if self.confirmation.is_some() {
                self.status = "Confirm or cancel the reviewed statement first".into();
                cx.notify();
                return;
            }
            if input.composing(window, cx) {
                self.status = "Finish editing the encrypted parameters before running".into();
                cx.notify();
                return;
            }
        }
        match self.statement(cx) {
            Ok(sql) => {
                self.execute(sql, None, cx);
                if self.encrypted.is_some() && self.run.is_some() {
                    self.focus_document(window, cx);
                }
            }
            Err(message) => {
                self.status = message;
                cx.notify();
            }
        }
    }

    fn execute(&mut self, mut sql: String, approval: Option<Approval>, cx: &mut Context<Self>) {
        let Some(session) = self.session(cx) else {
            return;
        };
        self.confirmation = None;
        self.error = None;
        let parameters = match self
            .encrypted
            .as_ref()
            .map(|input| input.lock(&session, &sql, cx))
            .transpose()
        {
            Ok(parameters) => parameters,
            Err(message) => {
                if approval.is_some()
                    || self
                        .encrypted
                        .as_ref()
                        .is_some_and(|input| !input.belongs_to(&session))
                {
                    self.encrypted = None;
                }
                self.status = message;
                cx.notify();
                return;
            }
        };
        self.next_request += 1;
        let request = self.next_request;
        let query_id = uuid::Uuid::new_v4().to_string();
        let reader = session.clone();
        let id = query_id.clone();
        let statement = sql.clone();
        let read = self
            .host
            .runtime
            .spawn(async move { reader.query(&statement, parameters, approval, &id).await });
        let abort = read.abort_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |this, cx| {
                if this.next_request != request {
                    return;
                }
                let session = this.run.take().map(|run| run.session);
                if !matches!(&result, Ok(Ok(QueryOutcome::NeedsConfirmation(..)))) {
                    this.encrypted = None;
                }
                match (result, session) {
                    (Ok(Ok(QueryOutcome::Results(sets))), session) => {
                        this.results = sets
                            .into_iter()
                            .enumerate()
                            .map(|(index, rows)| {
                                let summary = document_model::query_summary(&rows);
                                let page = document_model::grid_page(
                                    rows,
                                    request,
                                    None,
                                    false,
                                    if index == 0 {
                                        std::mem::take(&mut sql)
                                    } else {
                                        String::new()
                                    },
                                );
                                (summary, Rc::new(page))
                            })
                            .collect();
                        this.show_result(0, cx);
                        if session.is_some_and(|s| s.closed()) {
                            this.status
                                .push_str(" · Session closed. Reconnect to continue.");
                        }
                        if let Some((_, page)) = this.results.first() {
                            cx.emit(DocumentEvent::Latency(page.runtime_ms));
                        }
                    }
                    (
                        Ok(Ok(QueryOutcome::NeedsConfirmation(statements, approval))),
                        Some(session),
                    ) => {
                        this.status = "Confirmation required".into();
                        this.confirmation = Some(Confirmation {
                            approval,
                            sql,
                            statements,
                            session,
                        });
                    }
                    (Ok(Err(error)), Some(session)) => this.fail(&session, error, cx),
                    _ => this.status = "Stopped".into(),
                }
                cx.notify();
            })
            .ok();
        });
        self.status = "Running…".into();
        self.run = Some(Run {
            query_id,
            session,
            abort,
            _task: task,
        });
        cx.notify();
    }

    fn show_result(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some((summary, page)) = self.results.get(index) {
            self.result_index = index;
            self.status = summary.clone();
            self.grid
                .update(cx, |grid, cx| grid.table_page(page.clone(), cx));
            cx.notify();
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.run.is_some() {
            self.next_request += 1;
            self.stop_run(true);
            self.encrypted = None;
            self.changes.detach(cx);
            self.status = if self.engine == "ClickHouse" {
                "Stopped"
            } else {
                "Stopped waiting. Check the outcome before retrying"
            }
            .into();
            cx.notify();
        }
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        let connection = self.connection.clone();
        self.sessions
            .update(cx, |sessions, cx| sessions.connect(&connection, cx));
    }

    fn page(&mut self, next: bool, cx: &mut Context<Self>) {
        if self.changes.busy(cx) || self.run.is_some() {
            return;
        }
        let moved = if next {
            self.paging.next(self.has_more)
        } else {
            self.paging.previous()
        };
        if moved {
            self.load(cx);
        }
    }

    fn toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let running = self.run.is_some();
        let phase = self.connection_phase(cx);
        let connected = phase == ConnectionPhase::Connected;
        let idle = connected && !running && !self.changes.busy(cx);
        let mut bar = ui::toolbar();
        match &self.mode {
            Mode::Query => {
                bar = bar
                    .child(
                        ui::tool_button_accent(
                            "clickhouse-run",
                            "Run",
                            Some("⌘↵"),
                            connected
                                && !running
                                && !(self.encrypted.is_some() && self.confirmation.is_some()),
                        )
                        .on_click(cx.listener(|this, _, window, cx| this.run_statement(window, cx)))
                        .tooltip(ui::tooltip("Run statement or selection (Cmd-Enter)"))
                        .tooltip_show_delay(ui::tooltip_delay()),
                    )
                    .child(
                        ui::tool_button(
                            "clickhouse-stop",
                            "Stop",
                            Some("icons/stop.svg"),
                            running,
                            false,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                        .tooltip(ui::tooltip("Stop (Cmd-.)"))
                        .tooltip_show_delay(ui::tooltip_delay()),
                    );
                if connected
                    && self
                        .sessions
                        .read(cx)
                        .session(&self.connection)
                        .is_some_and(|s| s.always_encrypted())
                {
                    let toggle = ui::tool_button(
                        "sqlserver-encrypted-parameters",
                        "Encrypted parameters",
                        None,
                        !running,
                        self.encrypted.is_some(),
                    );
                    bar =
                        bar.child(
                            toggle
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_encrypted(window, cx)
                                }))
                                .tooltip(ui::tooltip(
                                    "Bind a value to each ? in one SQL statement. Close to clear.",
                                ))
                                .tooltip_show_delay(ui::tooltip_delay()),
                        );
                }
            }
            Mode::Data { .. } => {
                bar = ui::toolbar_strip()
                    .child(self.switch(false, cx))
                    .child(ui::separator())
                    .child(self.crumbs())
                    .when_some(self.paging.sort.as_ref(), |bar, (column, desc)| {
                        bar.child(ui::badge(format!(
                            "{column} {}",
                            if *desc { "desc" } else { "asc" }
                        )))
                    })
                    .child(ui::grow())
                    .child(
                        ui::icon_button(
                            "clickhouse-previous",
                            "Previous page",
                            "icons/chevron_left.svg",
                            idle && self.paging.offset > 0,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.page(false, cx))),
                    )
                    .child(ui::range_status(
                        "clickhouse-range",
                        self.rows.map(|rows| (self.paging.offset, rows)),
                    ))
                    .child(
                        ui::icon_button(
                            "clickhouse-next",
                            "Next page",
                            "icons/chevron_right.svg",
                            idle && self.has_more,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.page(true, cx))),
                    )
                    .child(
                        ui::icon_button(
                            "clickhouse-refresh",
                            "Refresh",
                            "icons/rotate_cw.svg",
                            idle,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    );
            }
            Mode::Structure { .. } => {
                bar = ui::toolbar_strip()
                    .child(self.switch(true, cx))
                    .child(ui::separator())
                    .child(self.crumbs())
                    .child(ui::grow())
                    .child(
                        ui::icon_button(
                            "clickhouse-refresh",
                            "Refresh",
                            "icons/rotate_cw.svg",
                            idle,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                    );
            }
        }
        if connected {
            bar = bar.child(
                ui::tool_button(
                    "server-tools",
                    "Server tools",
                    Some("icons/chevron_down.svg"),
                    idle,
                    self.tools_visible,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tools_visible = !this.tools_visible;
                    cx.notify();
                })),
            );
        }
        if !connected {
            bar = bar.child(ui::separator()).child(
                ui::tool_button(
                    "clickhouse-connect",
                    if phase == ConnectionPhase::Connecting {
                        "Connecting…"
                    } else {
                        "Connect"
                    },
                    Some("icons/power.svg"),
                    matches!(phase, ConnectionPhase::Idle | ConnectionPhase::Failed(_)),
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
            );
        }
        if self.mode == Mode::Query {
            if self.results.len() > 1 {
                bar = bar
                    .child(
                        ui::icon_button(
                            "previous-result",
                            "Previous result",
                            "icons/chevron_left.svg",
                            !running && self.result_index > 0,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_result(this.result_index.saturating_sub(1), cx)
                        })),
                    )
                    .child(ui::badge(format!(
                        "Result {} of {}",
                        self.result_index + 1,
                        self.results.len()
                    )))
                    .child(
                        ui::icon_button(
                            "next-result",
                            "Next result",
                            "icons/chevron_right.svg",
                            !running && self.result_index + 1 < self.results.len(),
                        )
                        .on_click(
                            cx.listener(|this, _, _, cx| {
                                this.show_result(this.result_index + 1, cx)
                            }),
                        ),
                    );
            }
            bar = bar.child(ui::grow()).child(self.crumbs());
        }
        bar
    }

    fn crumbs(&self) -> gpui::Div {
        match self.mode.object() {
            Some((database, name, kind)) => ui::crumbs(
                format!("{database} ·"),
                format!("{name} ({})", kind.label()),
            ),
            // The engine name is chrome, so it stays sans (D3).
            None => div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(style::S2))
                .text_color(style::dim())
                .when(self.engine != "ClickHouse", |bar| {
                    bar.child("Shared session ·")
                })
                .child(self.engine)
                .child(div().text_color(style::text()).child("Query")),
        }
    }

    /// The Data | Structure switch; the other side opens its own document.
    fn switch(&self, structure: bool, cx: &Context<Self>) -> gpui::Div {
        ui::view_switch(
            "clickhouse-view",
            structure,
            cx.listener(move |_, _, _, cx| {
                cx.emit(DocumentEvent::Open {
                    structure: !structure,
                })
            }),
        )
    }

    fn structure_view(page: &StructurePage) -> gpui::AnyElement {
        div()
            .flex()
            .flex_col()
            .child(structure_table::sections(
                "clickhouse-structure-sections",
                "Table structure, read only",
                &page.tables,
            ))
            .when(!page.ddl.is_empty(), |body| {
                body.child(structure_table::definition(
                    "clickhouse-ddl",
                    "DDL",
                    page.ddl.clone(),
                ))
            })
            .into_any_element()
    }
}

impl Render for ClickHouseDocument {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: gpui::AnyElement = match &self.mode {
            Mode::Query => {
                let editor = self
                    .editor
                    .as_ref()
                    .map(|(_, accessible)| accessible.clone());
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(gpui::relative(0.38))
                            .flex_none()
                            .p(px(style::S3))
                            .border_b_1()
                            .border_color(style::line_soft())
                            .font_family(style::MONO)
                            .text_size(px(style::FONT_DATA))
                            .children(editor),
                    )
                    .children(self.encrypted.as_ref().map(encrypted::Input::view))
                    .child(div().flex_1().min_h_0().child(self.grid.clone()))
                    .into_any_element()
            }
            Mode::Data { .. } => div()
                .flex_1()
                .min_h_0()
                .child(self.grid.clone())
                .into_any_element(),
            Mode::Structure { .. } => div()
                .id("clickhouse-structure-scroll")
                .track_focus(&self.focus)
                .tab_stop(true)
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(self.structure.as_ref().map(Self::structure_view))
                .into_any_element(),
        };
        div()
            .id("clickhouse-document")
            .role(Role::Group)
            .aria_label(SharedString::from(self.title()))
            .key_context("ClickHouseDocument")
            .on_action(
                cx.listener(|this, _: &RunStatement, window, cx| this.run_statement(window, cx)),
            )
            .on_action(cx.listener(|this, _: &StopQuery, _, cx| this.stop(cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(style::bg())
            .text_size(px(style::FONT))
            .child(self.toolbar(cx))
            .when(self.tools_visible, |root| root.child(self.server_tools(cx)))
            .when_some(self.confirmation.as_ref(), |root, confirmation| {
                let classes = confirmation
                    .statements
                    .iter()
                    .map(|statement| format!("{:?}", statement.class).to_lowercase())
                    .collect::<Vec<_>>()
                    .join(", ");
                root.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(style::S4))
                        .px(px(style::INSET_BAR))
                        .py(px(style::S3))
                        .bg(style::bad_fill())
                        .border_b_1()
                        .border_color(style::bad_line())
                        .text_color(style::bad_text())
                        .child(div().flex_1().child(format!(
                            "This connection's safe mode asks before running a {classes} statement."
                        )))
                        .child(
                            ui::button(
                                "clickhouse-confirm",
                                "Run anyway",
                                ui::Variant::Danger,
                                true,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(confirmation) = this.confirmation.take() {
                                    let current = this.sessions.read(cx).session(&this.connection);
                                    if current.is_some_and(|s| {
                                        !s.closed() && s.same(&confirmation.session)
                                    }) && this
                                        .statement(cx)
                                        .is_ok_and(|sql| sql == confirmation.sql)
                                    {
                                        this.execute(
                                            confirmation.sql,
                                            Some(confirmation.approval),
                                            cx,
                                        );
                                    } else {
                                        this.encrypted = None;
                                        this.status =
                                            "Statement or session changed. Run again to review."
                                                .into();
                                        cx.notify();
                                    }
                                }
                            })),
                        )
                        .child(
                            ui::button(
                                "clickhouse-cancel-confirm",
                                "Cancel",
                                ui::Variant::Ghost,
                                true,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirmation = None;
                                this.encrypted = None;
                                this.status = "Not run".into();
                                cx.notify();
                            })),
                        ),
                )
            })
            .when_some(self.error.clone(), |root, error| {
                root.child(div().px(px(style::S4)).py(px(style::S3)).child(ui::shake(
                    ("clickhouse-error-shake", self.error_seq as usize),
                    ui::error_banner("clickhouse-error", error),
                )))
            })
            .children(self.schema_bar(cx))
            .children(self.changes.view())
            .child(body)
            .child(
                ui::status_line()
                    .id("clickhouse-status")
                    .role(Role::Status)
                    .aria_label(SharedString::from(self.status.clone()))
                    .child(self.status.clone()),
            )
    }
}
