//! Connection-bound object Tool tab. Reads share the owned data worker; opening
//! a relation carries this document's connection, never navigator selection.
use crate::{
    accessible_editor::AccessibleEditor,
    catalog::Catalog,
    controller::{Host, TableCommand, TableControls, TableMessage, TableReceiver},
};
use dbunk_lib::backend::WorkspaceDocument;
use editor::Editor;
use gpui::{
    ClipboardItem, Context, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, Role, SharedString, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use std::{cell::Cell, rc::Rc, sync::Arc};

/// Width of the catalog search field.
const CATALOG_SEARCH: f32 = 260.;

/// Name, schema, kind, then the comment in the remaining width.
fn catalog_columns() -> [crate::ui::TableColumn; 4] {
    use crate::ui::TableColumn;
    [
        TableColumn::fixed("Name", 320.).mono(),
        TableColumn::fixed("Schema", 160.).mono(),
        TableColumn::fixed("Kind", 150.),
        TableColumn::flex("Comment"),
    ]
}
/// The unquoted object name, with a routine's argument list.
fn display_name(row: &crate::catalog::Row) -> String {
    match &row.entry.identity_args {
        Some(args) => format!("{}({args})", row.entry.name),
        None => row.entry.name.clone(),
    }
}
/// A comment's first line, bounded for a single table cell.
fn one_line(comment: &str) -> String {
    const MAX: usize = 200;
    let line = comment.lines().next().unwrap_or_default();
    let mut chars = line.chars();
    let mut text: String = chars.by_ref().take(MAX).collect();
    if chars.next().is_some() || comment.lines().nth(1).is_some() {
        text.push('…');
    }
    text
}
/// The row's kind icon. Cluster-level kinds the navigator tree has no
/// glyph for get their own, so no row falls back to a bare dot.
fn row_icon(kind: crate::catalog::Kind) -> (&'static str, gpui::Rgba) {
    match kind {
        crate::catalog::Kind::Role => ("icons/user_check.svg", crate::style::dim()),
        crate::catalog::Kind::Tablespace => ("icons/server.svg", crate::style::dim()),
        kind => crate::style::kind_icon(tree_kind(kind)),
    }
}
fn tree_kind(kind: crate::catalog::Kind) -> crate::style::TreeKind {
    use crate::{catalog::Kind, style::TreeKind as T};
    use dbunk_lib::backend::objects::PgObjectKind as K;
    match kind {
        Kind::Object(K::Schema) => T::Schema,
        Kind::Object(K::Table) => T::Table,
        Kind::Object(K::View) => T::View,
        Kind::Object(K::MaterializedView) => T::MaterializedView,
        Kind::Object(K::ForeignTable) => T::ForeignTable,
        Kind::Object(K::Function | K::Procedure | K::Aggregate) => T::Routine,
        Kind::Object(K::Sequence) => T::Sequence,
        Kind::Object(K::Type | K::Domain) => T::Type,
        Kind::Object(K::Extension) => T::Extension,
        Kind::EventTrigger => T::Event,
        Kind::Role | Kind::Tablespace => T::Other,
    }
}

mod ddl_export;
mod maintenance;
mod navigator;
mod object_ddl;
mod schema;
mod schema_edit;
mod sequence;
mod structure;
mod table_ddl;

pub enum CatalogEvent {
    DatabaseChanged(String),
    SchemasChanged,
    Changed,
    PersistApply(u64),
    OpenTable {
        connection: String,
        schema: String,
        table: String,
    },
}
#[derive(Clone, Copy)]
enum Action {
    TableDdl,
    SchemaAlter,
    DropObject,
    CreateView,
    CreateIndex,
    AddEnumValue,
    Schema,
    Maintenance,
    Sequence,
    Connect,
    Refresh,
    Cancel,
    Search,
    Open,
    Describe,
    Structure,
    DdlExport,
    DropImpact,
    Copy,
    Clear,
}
pub struct CatalogView {
    object_ddl: Option<Entity<crate::object_ddl_view::ObjectDdlView>>,
    object_ddl_recovery: Option<dbunk_lib::backend::WorkspaceObjectDdl>,
    object_ddl_events: Option<gpui::Subscription>,
    object_ddl_busy: bool,
    show_object_ddl: bool,
    table_ddl: Option<Entity<crate::table_ddl_view::TableDdlView>>,
    table_ddl_recovery: Option<dbunk_lib::backend::WorkspaceTableDdl>,
    table_ddl_events: Option<gpui::Subscription>,
    table_ddl_busy: bool,
    show_table_ddl: bool,
    schema_alter: Option<Entity<crate::schema_view::alter::SchemaAlterView>>,
    schema_alter_recovery: Option<dbunk_lib::backend::WorkspaceSchemaAlter>,
    schema_alter_events: Option<gpui::Subscription>,
    schema_alter_busy: bool,
    show_schema_alter: bool,
    schema_edit: schema_edit::SchemaEditLane,
    ddl_export: ddl_export::DdlExport,
    structure: Option<Entity<crate::table_structure_view::StructureView>>,
    incoming_structure: Option<crate::table_structure_model::Capture>,
    structure_events: Option<gpui::Subscription>,
    show_structure: bool,
    structure_current: bool,
    structure_navigation: Option<u64>,
    structure_after_connect: Option<dbunk_lib::backend::table_structure::TableStructureRequest>,
    describe_after_connect: Option<dbunk_lib::backend::objects::PgObjectRef>,
    maintenance: Option<Entity<crate::maintenance_view::MaintenanceView>>,
    maintenance_recovery: Option<dbunk_lib::backend::WorkspaceMaintenance>,
    maintenance_events: Option<gpui::Subscription>,
    maintenance_busy: bool,
    show_maintenance: bool,
    sequence: Option<Entity<crate::sequence_view::SequenceView>>,
    sequence_events: Option<gpui::Subscription>,
    sequence_busy: bool,
    show_sequence: bool,
    schema: Option<Entity<crate::schema_view::SchemaView>>,
    schema_recovery: Option<dbunk_lib::backend::WorkspaceSchemaChanges>,
    schema_events: Option<gpui::Subscription>,
    schema_busy: bool,
    apply_ids: Rc<Cell<u64>>,
    show_schema: bool,
    host: Arc<Host>,
    id: String,
    connection: Option<String>,
    wake: async_channel::Sender<()>,
    controls: Option<TableControls>,
    receiver: Option<TableReceiver>,
    ready: bool,
    budget: Rc<Cell<usize>>,
    catalog: Option<Catalog>,
    schema_choices_current: bool,
    visible: Vec<usize>,
    selected: usize,
    applied_search: String,
    search: Entity<Editor>,
    accessible: Entity<AccessibleEditor>,
    incoming_details: Option<crate::object_details::Details>,
    details: Option<Entity<crate::object_details::DetailsView>>,
    details_events: Option<gpui::Subscription>,
    show_details: bool,
    root: FocusHandle,
    list: FocusHandle,
    buttons: Vec<FocusHandle>,
    /// The open Actions menu's keyboard state.
    menu: Option<crate::ui::popover::MenuNav>,
    menu_anchor: crate::ui::popover::AnchorSlot,
    menu_focus: FocusHandle,
    menu_trigger: FocusHandle,
    scroll: UniformListScrollHandle,
    previous_focus: Option<FocusHandle>,
    editable: bool,
    busy: bool,
    next: u64,
    pending: Option<u64>,
    cancellation_requested: bool,
    status: String,
    failure: Option<String>,
}
impl EventEmitter<CatalogEvent> for CatalogView {}
impl CatalogView {
    pub fn new(
        host: Arc<Host>,
        document: &mut WorkspaceDocument,
        wake: async_channel::Sender<()>,
        budget: Rc<Cell<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search objects", window, cx);
            editor
        });
        let accessible = cx.new(|cx| {
            AccessibleEditor::field(
                search.clone(),
                "Search object names, schemas or signatures",
                false,
                cx,
            )
        });
        Self {
            object_ddl: None,
            object_ddl_recovery: document.object_ddl.take(),
            object_ddl_events: None,
            object_ddl_busy: false,
            show_object_ddl: false,
            table_ddl: None,
            table_ddl_recovery: document.table_ddl.take(),
            table_ddl_events: None,
            table_ddl_busy: false,
            show_table_ddl: false,
            schema_alter: None,
            schema_alter_recovery: document.schema_alter.take(),
            schema_alter_events: None,
            schema_alter_busy: false,
            show_schema_alter: false,
            schema_edit: schema_edit::SchemaEditLane::new(document.schema_edit.take()),
            ddl_export: ddl_export::DdlExport::default(),
            structure: None,
            incoming_structure: None,
            structure_events: None,
            show_structure: false,
            structure_current: false,
            structure_navigation: None,
            structure_after_connect: None,
            describe_after_connect: None,
            maintenance: None,
            maintenance_recovery: document.maintenance.take(),
            maintenance_events: None,
            maintenance_busy: false,
            show_maintenance: false,
            sequence: None,
            sequence_events: None,
            sequence_busy: false,
            show_sequence: false,
            schema: None,
            schema_recovery: document.schema_changes.take(),
            schema_events: None,
            schema_busy: false,
            apply_ids: Rc::new(Cell::new(0)),
            show_schema: false,
            host,
            id: document.id.clone(),
            connection: document.connection_id.clone(),
            wake,
            controls: None,
            receiver: None,
            ready: false,
            budget,
            catalog: None,
            schema_choices_current: false,
            visible: vec![],
            selected: 0,
            applied_search: String::new(),
            search,
            accessible,
            incoming_details: None,
            details: None,
            details_events: None,
            show_details: false,
            root: cx.focus_handle(),
            list: cx.focus_handle(),
            buttons: (0..20).map(|_| cx.focus_handle()).collect(),
            menu: None,
            menu_anchor: crate::ui::popover::anchor_slot(),
            menu_focus: cx.focus_handle(),
            menu_trigger: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            previous_focus: None,
            editable: true,
            busy: false,
            next: 0,
            pending: None,
            cancellation_requested: false,
            status: "Disconnected".into(),
            failure: None,
        }
    }
    /// Suggestions reuse the admitted catalog only; this never starts a read.
    pub fn visit_cached_schemas(&self, connection: &str, visit: &mut dyn FnMut(&str)) {
        if !self.ready
            || !self.schema_choices_current
            || self.connection.as_deref() != Some(connection)
        {
            return;
        }
        if let Some(catalog) = &self.catalog {
            for row in &catalog.rows {
                if matches!(
                    row.kind,
                    crate::catalog::Kind::Object(dbunk_lib::backend::objects::PgObjectKind::Schema)
                ) {
                    visit(&row.entry.name);
                }
            }
        }
    }
    pub fn status(&self) -> &str {
        &self.status
    }
    pub fn has_pending(&self) -> bool {
        self.busy
            || self.schema_busy
            || self.maintenance_busy
            || self.table_ddl_busy
            || self.sequence_busy
            || self.schema_alter_busy
            || self.object_ddl_busy
            || self.schema_edit.busy
    }
    pub fn set_editable(&mut self, editable: bool, cx: &mut Context<Self>) {
        self.editable = editable;
        self.search
            .update(cx, |editor, _| editor.set_read_only(!editable));
        self.sync_table_ddl(cx);
        self.sync_schema_alter(cx);
        self.sync_object_ddl(cx);
        cx.notify();
    }
    pub fn focus_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_object_ddl
            && let Some(view) = &self.object_ddl
        {
            window.focus(&view.focus_handle(cx), cx);
        } else if self.show_table_ddl
            && let Some(view) = &self.table_ddl
        {
            window.focus(&view.focus_handle(cx), cx);
        } else if self.show_schema_alter
            && let Some(view) = &self.schema_alter
        {
            window.focus(&view.focus_handle(cx), cx);
        } else if self.ddl_export.show
            && let Some(view) = &self.ddl_export.view
        {
            window.focus(&view.read(cx).focus(cx), cx);
        } else if self.show_structure
            && let Some(view) = &self.structure
        {
            window.focus(&view.read(cx).focus(cx), cx);
        } else if self.show_maintenance
            && let Some(view) = &self.maintenance
        {
            window.focus(&view.focus_handle(cx), cx);
        } else if self.show_sequence
            && let Some(view) = &self.sequence
        {
            window.focus(&view.focus_handle(cx), cx);
        } else if self.show_details
            && let Some(details) = &self.details
        {
            window.focus(&details.read(cx).focus(cx), cx);
        } else {
            window.focus(self.previous_focus.as_ref().unwrap_or(&self.list), cx);
        }
    }
    pub fn remember_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.root.contains_focused(window, cx)
            || self
                .object_ddl
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .table_ddl
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .schema_alter
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .ddl_export
                .view
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .structure
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .details
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
            || self
                .sequence
                .as_ref()
                .is_some_and(|view| view.read(cx).contains_focus(window, cx))
        {
            self.previous_focus = window.focused(cx);
        }
    }
    pub fn bind_connection(&mut self, id: String, cx: &mut Context<Self>) {
        if self.connection.as_ref() == Some(&id) {
            return;
        }
        if self.connection.as_ref() != Some(&id)
            && (self.has_schema_changes(cx)
                || self.has_maintenance_changes(cx)
                || self.has_table_ddl_changes(cx)
                || self.has_sequence_changes(cx)
                || self.has_schema_alter_changes(cx)
                || self.has_object_ddl_changes(cx)
                || self.has_schema_edit_changes(cx))
        {
            self.status =
                "Finish or reconcile the retained Objects review before changing its connection"
                    .into();
            cx.notify();
            return;
        }
        if self.controls.is_none() {
            self.object_ddl = None;
            self.object_ddl_events = None;
            self.show_object_ddl = false;
            self.table_ddl = None;
            self.table_ddl_events = None;
            self.show_table_ddl = false;
            self.sequence = None;
            self.sequence_events = None;
            self.show_sequence = false;
            self.schema_alter = None;
            self.schema_alter_events = None;
            self.show_schema_alter = false;
            self.connection = Some(id);
            self.clear_results(cx);
        }
    }
    pub fn begin_connect(&mut self, cx: &mut Context<Self>) {
        if !self.editable || self.controls.is_some() {
            return;
        }
        let Some(connection) = &self.connection else {
            self.status = "Select a connection".into();
            cx.notify();
            return;
        };
        match self
            .host
            .open_table_document(self.id.clone(), connection.clone(), self.wake.clone())
        {
            Ok((controls, receiver)) => {
                self.controls = Some(controls);
                self.receiver = Some(receiver);
                self.ready = false;
                self.busy = true;
                self.failure = None;
                self.status = "Connecting catalog".into();
            }
            Err(error) => self.status = error.into(),
        }
        cx.notify();
    }
    /// A restore changed this connection. Stop the metadata/data lane and
    /// preserve staged intent; query sessions are owned by a different lane.
    pub fn invalidate_after_restore(&mut self, cx: &mut Context<Self>) {
        if let Some(controls) = &self.controls {
            controls.stop();
            self.ready = false;
            self.structure_current = false;
            self.ddl_export.current = false;
            self.schema_choices_current = false;
            self.status =
                "Database may have changed; waiting for the owned Objects worker to close".into();
            cx.emit(CatalogEvent::SchemasChanged);
            cx.notify();
            return;
        }
        self.mark_disconnected(cx);
        self.status =
            "Database may have changed; reconnect and refresh before using retained data".into();
        cx.notify();
    }
    pub fn mark_disconnected(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = &self.object_ddl {
            view.update(cx, |view, cx| view.disconnected(cx));
        }
        self.object_ddl_busy = false;
        if let Some(view) = &self.table_ddl {
            view.update(cx, |view, cx| view.disconnected(cx));
        }
        self.table_ddl_busy = false;
        if let Some(view) = &self.schema_alter {
            view.update(cx, |view, cx| view.disconnected(cx));
        }
        self.schema_alter_busy = false;
        self.schema_edit_disconnected(cx);
        self.ddl_export.incoming = None;
        self.ddl_export.current = false;
        self.incoming_structure = None;
        self.structure_current = false;
        self.structure_navigation = None;
        self.structure_after_connect = None;
        self.describe_after_connect = None;
        if let Some(view) = &self.maintenance {
            view.update(cx, |view, cx| view.disconnected(cx));
        }
        self.maintenance_busy = false;
        if let Some(view) = &self.sequence {
            view.update(cx, |view, cx| view.disconnected(cx));
        }
        self.sequence_busy = false;
        if let Some(schema) = &self.schema {
            schema.update(cx, |view, cx| view.disconnected(cx));
        }
        self.schema_busy = false;
        self.controls = None;
        self.receiver = None;
        self.ready = false;
        self.busy = false;
        self.pending = None;
        self.cancellation_requested = false;
        self.schema_choices_current = false;
        self.status = "Disconnected; retained catalog may be stale".into();
        cx.emit(CatalogEvent::SchemasChanged);
        cx.notify();
    }
    pub fn clear_results(&mut self, cx: &mut Context<Self>) {
        if self.has_pending() {
            return;
        }
        self.ddl_export = ddl_export::DdlExport::default();
        self.visible.clear();
        self.catalog = None;
        self.schema_choices_current = false;
        cx.emit(CatalogEvent::SchemasChanged);
        self.structure_current = false;
        self.structure_navigation = None;
        self.incoming_structure = None;
        self.structure = None;
        self.structure_events = None;
        self.show_structure = false;
        self.incoming_details = None;
        self.details = None;
        self.details_events = None;
        self.show_details = false;
        self.previous_focus = None;
        self.selected = 0;
        cx.notify();
    }
    fn load(&mut self, cx: &mut Context<Self>) {
        if !self.editable
            || self.busy
            || self.schema_busy
            || self.maintenance_busy
            || self.table_ddl_busy
            || self.sequence_busy
            || self.schema_alter_busy
            || self.object_ddl_busy
            || !self.ready
        {
            return;
        }
        self.next = self.next.wrapping_add(1);
        match self
            .controls
            .as_ref()
            .ok_or("Connect first")
            .and_then(|controls| controls.send(TableCommand::Catalog(self.next)))
        {
            Ok(()) => {
                self.busy = true;
                self.pending = Some(self.next);
                self.cancellation_requested = false;
                self.status = "Loading catalog; retained results may be stale".into()
            }
            Err(error) => self.status = error.into(),
        }
        cx.notify();
    }
    fn filter(&mut self, cx: &mut Context<Self>) {
        if self.search.read(cx).buffer().read(cx).len(cx).0 > 8192 {
            self.status = "Search exceeds 8 KiB; previous filter preserved".into();
            return;
        }
        let search = self.search.read(cx).text(cx);
        self.applied_search = search.clone();
        self.visible = self
            .catalog
            .as_ref()
            .map(|catalog| catalog.matching(&search))
            .unwrap_or_default();
        self.selected = 0;
        self.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
    }
    pub fn drain_one(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(message) = self
            .receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv())
        else {
            return false;
        };
        let message = message.into_message();
        if matches!(&message, TableMessage::SchemaEdit(..)) {
            self.route_schema_edit(message, cx);
            return true;
        }
        // Table and existing-schema DDL share reply variants; route by family.
        if matches!(
            &message,
            TableMessage::TableDdlObserved(_, crate::controller::DdlObserved::Schema(_))
                | TableMessage::TableDdlReviewed(_, crate::controller::DdlReviewed::Schema(_))
                | TableMessage::TableDdlApplied(_, crate::controller::DdlApplied::Schema(_))
        ) {
            if let Some(view) = &self.schema_alter {
                view.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if matches!(
            &message,
            TableMessage::TableDdlObserved(_, crate::controller::DdlObserved::Object(_))
                | TableMessage::TableDdlReviewed(_, crate::controller::DdlReviewed::Object(_))
                | TableMessage::TableDdlApplied(_, crate::controller::DdlApplied::Object(_))
        ) {
            if let Some(view) = &self.object_ddl {
                view.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if matches!(
            &message,
            TableMessage::TableDdlObserved(..)
                | TableMessage::TableDdlReviewed(..)
                | TableMessage::TableDdlApplied(..)
        ) {
            if let Some(view) = &self.table_ddl {
                view.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if matches!(
            &message,
            TableMessage::MaintenanceReviewed(..) | TableMessage::MaintenanceApplied(..)
        ) {
            if let Some(view) = &self.maintenance {
                view.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if matches!(&message, TableMessage::Sequence(..)) {
            if let Some(view) = &self.sequence {
                view.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if matches!(
            &message,
            TableMessage::SchemaReviewed(..) | TableMessage::SchemaApplied(..)
        ) {
            if let Some(schema) = &self.schema {
                schema.update(cx, |view, cx| view.receive(message, cx));
            }
            return true;
        }
        if self.cancellation_requested
            && match &message {
                TableMessage::Catalog(id, _)
                | TableMessage::Structure(id, _)
                | TableMessage::DdlExport(id, _)
                | TableMessage::Description(id, _)
                | TableMessage::DropImpact(id, _, _) => self.pending == Some(*id),
                _ => false,
            }
        {
            self.pending = None;
            self.busy = false;
            self.cancellation_requested = false;
            self.structure_navigation = None;
            self.status = "Catalog read cancelled; late reply discarded".into();
            cx.notify();
            return true;
        }
        match message {
            TableMessage::Opened => {
                self.ready = true;
                self.busy = false;
                if self.cancellation_requested {
                    self.structure_after_connect = None;
                    self.describe_after_connect = None;
                    self.cancellation_requested = false;
                    self.status = "Connected; cancelled metadata read was not dispatched".into();
                } else if let Some(request) = self.structure_after_connect.take() {
                    self.request_structure(request);
                } else if let Some(reference) = self.describe_after_connect.take() {
                    self.request_description(reference, false);
                } else {
                    self.load(cx);
                }
            }
            TableMessage::Catalog(id, result) if self.pending == Some(id) => {
                self.pending = None;
                self.busy = false;
                match result {
                    Ok(catalog) => match Catalog::new(catalog, self.budget.clone()) {
                        Ok(catalog) => {
                            let count = catalog.rows.len();
                            let partial = catalog.truncated.len();
                            self.visible = catalog.matching(&self.applied_search);
                            self.selected = 0;
                            self.catalog = Some(catalog);
                            self.schema_choices_current = true;
                            cx.emit(CatalogEvent::SchemasChanged);
                            self.status = format!(
                                "{count} objects{}",
                                if partial > 0 {
                                    format!(
                                        "; {partial} catalog groups truncated (2,000 per group)"
                                    )
                                } else {
                                    String::new()
                                }
                            );
                        }
                        Err(error) => self.status = format!("{error}; previous catalog retained"),
                    },
                    Err(error) => {
                        self.status =
                            format!("Catalog read failed: {error:?}; previous catalog retained")
                    }
                }
            }
            TableMessage::DdlExport(id, result) if self.pending == Some(id) => {
                self.settle_ddl_export(result);
            }
            TableMessage::Structure(id, result) if self.pending == Some(id) => {
                self.settle_structure(id, result, cx)
            }
            TableMessage::Description(id, result) if self.pending == Some(id) => {
                self.pending = None;
                self.busy = false;
                match result {
                    Ok(description) => {
                        match crate::object_details::Details::new(description, self.budget.clone())
                        {
                            Ok(details) => {
                                self.incoming_details = Some(details);
                                self.status = "Object metadata loaded".into();
                            }
                            Err(error) => self.status = error.into(),
                        }
                    }
                    Err(error) => self.status = format!("Object description refused: {error:?}"),
                }
            }
            TableMessage::DropImpact(id, reference, result) if self.pending == Some(id) => {
                self.pending = None;
                self.busy = false;
                match result {
                    Ok(impact) => match crate::object_details::Details::drop_impact(
                        reference,
                        impact,
                        self.budget.clone(),
                    ) {
                        Ok(details) => {
                            self.incoming_details = Some(details);
                            self.status = "Read-only drop impact loaded".into();
                        }
                        Err(error) => self.status = error.into(),
                    },
                    Err(error) => self.status = format!("Drop impact refused: {error:?}"),
                }
            }
            TableMessage::Structure(..)
            | TableMessage::StreamWholeTable(..)
            | TableMessage::WholeTableExport(..)
            | TableMessage::DdlExport(..)
            | TableMessage::Catalog(..)
            | TableMessage::Description(..)
            | TableMessage::DropImpact(..) => {}
            TableMessage::Error(error) => {
                self.status = format!("Catalog failed: {error}");
                self.failure = Some(self.status.clone());
            }
            TableMessage::Closed(result) => {
                self.mark_disconnected(cx);
                self.status = match result {
                    Ok(dbunk_lib::backend::data::DataCloseOutcome::Closed) => self
                        .failure
                        .take()
                        .unwrap_or_else(|| "Catalog disconnected".into()),
                    Ok(dbunk_lib::backend::data::DataCloseOutcome::ConnectionDataClosed) => {
                        "All data documents on this connection closed during cleanup".into()
                    }
                    Err(error) => format!("Catalog cleanup failed: {error}"),
                };
            }
            _ => self.status = "Unexpected data reply in catalog document".into(),
        }
        cx.notify();
        true
    }
    fn describe(&mut self, impact: bool, _cx: &mut Context<Self>) {
        if !self.editable
            || self.busy
            || self.schema_busy
            || self.maintenance_busy
            || self.table_ddl_busy
            || self.sequence_busy
            || self.schema_alter_busy
            || self.object_ddl_busy
            || !self.ready
        {
            return;
        }
        let Some(reference) = self
            .visible
            .get(self.selected)
            .and_then(|i| self.catalog.as_ref()?.rows.get(*i))
            .and_then(|row| row.reference())
        else {
            self.status = "Descriptions are not available for this cluster object kind".into();
            return;
        };
        self.request_description(reference, impact);
    }
    fn enabled(&self, action: Action) -> bool {
        if !self.editable {
            return false;
        }
        let selected = self.visible.get(self.selected).is_some();
        if self.table_ddl_busy {
            return matches!(action, Action::TableDdl);
        }
        if self.sequence_busy {
            // Keep the owning tool reachable so its cancel control remains.
            return matches!(action, Action::Sequence);
        }
        if self.schema_alter_busy {
            // Keep the owning review reachable for its cancel control.
            return matches!(action, Action::SchemaAlter);
        }
        if self.object_ddl_busy {
            // Keep the owned review reachable for Cancel until it settles.
            return matches!(
                action,
                Action::DropObject
                    | Action::CreateView
                    | Action::CreateIndex
                    | Action::AddEnumValue
            );
        }
        if self.maintenance_busy {
            // Back may hide an owned operation. Keep its review reachable so
            // its cancel control remains available until the worker settles.
            return matches!(action, Action::Maintenance);
        }
        if self.schema_busy {
            return false;
        }
        match action {
            Action::TableDdl => !self.busy && self.connection.is_some(),
            Action::SchemaAlter => {
                !self.busy
                    && self.connection.is_some()
                    && (self.selected_schema().is_some()
                        || self.schema_alter.is_some()
                        || self.schema_alter_recovery.is_some())
            }
            // A retained or restored change reopens without a selection.
            Action::DropObject
            | Action::CreateView
            | Action::CreateIndex
            | Action::AddEnumValue => {
                !self.busy
                    && self.connection.is_some()
                    && (selected || self.object_ddl.is_some() || self.object_ddl_recovery.is_some())
            }
            Action::Schema | Action::Maintenance | Action::DdlExport => {
                !self.busy && self.connection.is_some()
            }
            Action::Sequence => {
                !self.busy
                    && (self.selected_sequence().is_some()
                        || self.sequence.is_some() && !self.show_sequence)
            }
            Action::Connect => self.controls.is_none() && !self.busy,
            Action::Refresh => self.ready && !self.busy,
            Action::Cancel => self.controls.is_some() && self.busy,
            Action::Search => self.catalog.is_some(),
            Action::Open => selected && !self.busy,
            Action::Structure => {
                self.ready
                    && !self.busy
                    && self
                        .visible
                        .get(self.selected)
                        .and_then(|i| self.catalog.as_ref()?.rows.get(*i))
                        .is_some_and(|row| row.kind.relation())
            }
            Action::Describe | Action::DropImpact => selected && self.ready && !self.busy,
            Action::Copy => selected,
            Action::Clear => !self.busy,
        }
    }
    fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled(action) {
            return;
        }
        match action {
            Action::TableDdl => {
                self.show_sequence = false;
                self.open_table_ddl(None, window, cx)
            }
            Action::Schema => {
                self.show_sequence = false;
                self.open_schema(window, cx)
            }
            Action::Sequence => self.open_sequence(window, cx),
            Action::SchemaAlter => {
                self.show_sequence = false;
                self.open_schema_alter(window, cx)
            }
            Action::DropObject => self.open_object_ddl(Some(true), window, cx),
            Action::CreateView => self.open_object_ddl(Some(false), window, cx),
            Action::CreateIndex => {
                self.open_object_ddl_for(Some(object_ddl::ObjectDdlStart::CreateIndex), window, cx)
            }
            Action::AddEnumValue => {
                self.open_object_ddl_for(Some(object_ddl::ObjectDdlStart::AddEnumValue), window, cx)
            }
            Action::DdlExport => self.show_ddl_export(window, cx),
            Action::Maintenance => {
                self.show_sequence = false;
                self.open_maintenance(window, cx)
            }
            Action::Connect => self.begin_connect(cx),
            Action::Refresh => self.load(cx),
            Action::Cancel => {
                self.structure_after_connect = None;
                self.describe_after_connect = None;
                if self.busy
                    && let Some(controls) = &self.controls
                {
                    controls.cancel();
                    self.cancellation_requested = true;
                    self.status = "Catalog cancellation requested; waiting for outcome".into();
                }
            }
            Action::Search => self.filter(cx),
            Action::Clear => self.clear_results(cx),
            Action::Copy => {
                if let Some(row) = self
                    .visible
                    .get(self.selected)
                    .and_then(|i| self.catalog.as_ref()?.rows.get(*i))
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(row.qualified()));
                }
            }
            Action::Structure => self.inspect_structure(),
            Action::Describe => self.describe(false, cx),
            Action::DropImpact => self.describe(true, cx),
            Action::Open => {
                if self.busy {
                    return;
                }
                if let Some(row) = self
                    .visible
                    .get(self.selected)
                    .and_then(|i| self.catalog.as_ref()?.rows.get(*i))
                {
                    if row.kind.relation()
                        && let (Some(connection), Some(schema)) = (&self.connection, &row.schema)
                    {
                        cx.emit(CatalogEvent::OpenTable {
                            connection: connection.clone(),
                            schema: schema.clone(),
                            table: row.entry.name.clone(),
                        });
                    } else {
                        self.describe(false, cx);
                    }
                }
            }
        }
        let _ = window;
        cx.notify();
    }
    /// The Actions menu: drafts and tools that are not a direct action on
    /// the selected row, grouped create / change / tools / drop. `None` is a
    /// divider; the flag marks a destructive row.
    fn menu_entries(&self, cx: &gpui::App) -> Vec<Option<(&'static str, Action, bool)>> {
        let schema_draft = self.schema_recovery.is_some()
            || self
                .schema
                .as_ref()
                .is_some_and(|schema| schema.read(cx).has_changes());
        vec![
            Some((
                if schema_draft {
                    "Schema draft"
                } else {
                    "Create schema"
                },
                Action::Schema,
                false,
            )),
            Some(("Create view", Action::CreateView, false)),
            Some(("Create index", Action::CreateIndex, false)),
            Some(("Add enum value", Action::AddEnumValue, false)),
            None,
            Some((
                if self.has_schema_alter_changes(cx) {
                    "Schema change draft"
                } else {
                    "Alter schema"
                },
                Action::SchemaAlter,
                false,
            )),
            Some(("Table change draft", Action::TableDdl, false)),
            Some(("Sequence", Action::Sequence, false)),
            None,
            Some(("Export DDL", Action::DdlExport, false)),
            Some(("Maintenance", Action::Maintenance, false)),
            None,
            Some(("Drop impact", Action::DropImpact, false)),
            Some(("Drop object", Action::DropObject, true)),
        ]
    }
    /// The menu's rows without dividers, in `MenuNav` order.
    fn menu_actions(&self, cx: &gpui::App) -> Vec<(&'static str, Action, bool)> {
        self.menu_entries(cx).into_iter().flatten().collect()
    }
    fn menu_enabled(&self, cx: &gpui::App) -> bool {
        self.menu_actions(cx)
            .iter()
            .any(|(_, action, _)| self.enabled(*action))
    }
    fn toggle_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.close_menu(window, cx);
            return;
        }
        if !self.menu_enabled(cx) {
            return;
        }
        let actions = self.menu_actions(cx);
        let mut nav = crate::ui::popover::MenuNav::new(actions.len());
        nav.highlighted = actions
            .iter()
            .position(|(_, action, _)| self.enabled(*action))
            .unwrap_or(0);
        self.menu = Some(nav);
        window.focus(&self.menu_focus, cx);
        cx.notify();
    }
    fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            if self.menu_focus.contains_focused(window, cx) {
                window.focus(&self.menu_trigger, cx);
            }
            cx.notify();
        }
    }
    /// Runs a menu row. The trigger takes focus first so a tool that does
    /// not claim focus leaves it on a live control, not the closed panel.
    fn choose_menu(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled(action) {
            return;
        }
        self.close_menu(window, cx);
        self.activate(action, window, cx);
    }
    fn menu_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(nav) = self.menu.as_mut() else {
            return;
        };
        match nav.key(&event.keystroke.key) {
            crate::ui::popover::MenuKey::Moved => cx.notify(),
            crate::ui::popover::MenuKey::Dismiss => self.close_menu(window, cx),
            crate::ui::popover::MenuKey::Activate(index) => {
                if let Some((_, action, _)) = self.menu_actions(cx).get(index).copied() {
                    self.choose_menu(action, window, cx);
                }
            }
            crate::ui::popover::MenuKey::Ignored => return,
        }
        cx.stop_propagation();
    }
    /// Shown in place of the list while no catalog is loaded: what is
    /// missing and, when disconnected, the one action that fixes it.
    fn empty_list(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let (title, body, connect) = if self.controls.is_none() && self.busy {
            (
                "Connecting…",
                "Opening a session for this connection.",
                false,
            )
        } else if self.controls.is_none() {
            (
                "Not connected",
                "Connect to list schemas, tables and other objects.",
                true,
            )
        } else if self.busy {
            (
                "Loading objects…",
                "Reading the catalog from the server.",
                false,
            )
        } else {
            ("No objects loaded", "Refresh to read the catalog.", false)
        };
        let action = connect.then(|| {
            let weak = cx.entity().downgrade();
            let enabled = self.enabled(Action::Connect);
            crate::ui::button(
                ("catalog-action", 0usize),
                "Connect",
                crate::ui::Variant::Primary,
                enabled,
            )
            .track_focus(&self.buttons[0])
            .tab_stop(enabled)
            .tab_index(0)
            .on_click(cx.listener(|this, _, window, cx| this.activate(Action::Connect, window, cx)))
            .on_a11y_action(gpui::accesskit::Action::Click, move |_, window, cx| {
                weak.update(cx, |this, cx| this.activate(Action::Connect, window, cx))
                    .ok();
            })
            .into_any_element()
        });
        crate::ui::empty_state("icons/database_zap.svg", title, Some(body.into()), action)
            .into_any_element()
    }
    fn menu_button(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let enabled = self.menu_enabled(cx);
        let open = self.menu.is_some();
        let weak = cx.entity().downgrade();
        crate::ui::tool_button("catalog-actions", "Actions", None, enabled, false)
            .aria_expanded(open)
            .relative()
            .when(open, |button| button.bg(crate::style::hover()))
            .child(
                gpui::svg()
                    .path("icons/chevron_down.svg")
                    .size(px(crate::style::ICON))
                    .flex_none()
                    .text_color(if enabled {
                        crate::style::dim()
                    } else {
                        crate::style::faint()
                    }),
            )
            .child(crate::ui::popover::probe(self.menu_anchor.clone()))
            .track_focus(&self.menu_trigger)
            .tab_stop(enabled)
            .tab_index(0)
            .on_click(cx.listener(|this, _, window, cx| this.toggle_menu(window, cx)))
            .on_a11y_action(gpui::accesskit::Action::Click, move |_, window, cx| {
                weak.update(cx, |this, cx| this.toggle_menu(window, cx))
                    .ok();
            })
            .into_any_element()
    }
    fn render_menu(&self, cx: &Context<Self>) -> Option<gpui::AnyElement> {
        let nav = self.menu?;
        let anchor = self.menu_anchor.get()?;
        let mut panel = crate::ui::popover::panel("catalog-actions-menu", Role::Menu, "Actions")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(Self::menu_key))
            .on_mouse_down_out(
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    // The trigger's own click toggles; closing here would reopen it.
                    if !anchor.contains(&event.position) {
                        this.menu = None;
                        cx.notify();
                    }
                }),
            );
        let mut index = 0;
        for entry in self.menu_entries(cx) {
            let Some((label, action, danger)) = entry else {
                panel = panel.child(crate::ui::popover::divider());
                continue;
            };
            let enabled = self.enabled(action);
            let highlighted = nav.highlighted == index;
            let id = ("catalog-menu-item", index);
            let item = if danger {
                crate::ui::popover::danger_item(id, label, None, highlighted, enabled)
            } else {
                crate::ui::popover::item(id, label, None, None, highlighted, enabled)
            };
            let weak = cx.entity().downgrade();
            panel = panel.child(
                item.on_click(
                    cx.listener(move |this, _, window, cx| this.choose_menu(action, window, cx)),
                )
                .on_a11y_action(
                    gpui::accesskit::Action::Click,
                    move |_, window, cx| {
                        weak.update(cx, |this, cx| this.choose_menu(action, window, cx))
                            .ok();
                    },
                ),
            );
            index += 1;
        }
        Some(
            crate::ui::popover::layer(anchor, crate::ui::popover::Placement::BelowEnd, panel)
                .into_any_element(),
        )
    }
    fn button(
        &self,
        index: usize,
        label: &'static str,
        action: Action,
        cx: &Context<Self>,
    ) -> gpui::AnyElement {
        let weak = cx.entity().downgrade();
        let enabled = self.enabled(action);
        // The shared toolbar button: label is the AX name, disabled state is
        // exposed by the primitive.
        // Row and session actions carry their icon; the label stays the AX
        // name.
        let icon = match action {
            Action::Search => Some("icons/magnifying_glass.svg"),
            Action::Clear => Some("icons/eraser.svg"),
            Action::Open => Some("icons/arrow_up_right.svg"),
            Action::Structure => Some("icons/list_tree.svg"),
            Action::Describe => Some("icons/info.svg"),
            Action::Copy => Some("icons/copy.svg"),
            Action::Connect => Some("icons/power.svg"),
            Action::Refresh => Some("icons/rotate_cw.svg"),
            Action::Cancel => Some("icons/stop.svg"),
            _ => None,
        };
        crate::ui::tool_button(("catalog-action", index), label, icon, enabled, false)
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
impl Render for CatalogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_table_ddl(cx);
        self.sync_schema_alter(cx);
        self.sync_object_ddl(cx);
        let maintenance_idle = self.others_idle(object_ddl::Lane::Maintenance);
        if let Some(view) = &self.maintenance {
            view.update(cx, |view, _| {
                view.set_runtime(
                    self.controls.clone(),
                    self.ready && maintenance_idle,
                    self.editable && maintenance_idle,
                )
            });
        }
        let sequence_idle = self.others_idle(object_ddl::Lane::Sequence);
        if let Some(view) = &self.sequence {
            view.update(cx, |view, cx| {
                view.set_runtime(
                    self.controls.clone(),
                    self.ready && sequence_idle,
                    self.editable && sequence_idle,
                    cx,
                )
            });
        }
        let schema_idle = self.others_idle(object_ddl::Lane::Schema);
        if let Some(schema) = &self.schema {
            schema.update(cx, |view, cx| {
                view.set_runtime(
                    self.controls.clone(),
                    self.ready && schema_idle,
                    self.editable && schema_idle,
                    cx,
                )
            });
        }
        self.sync_ddl_export(window, cx);
        if self.ddl_export.show
            && let Some(view) = &self.ddl_export.view
        {
            return view.clone().into_any_element();
        }
        self.render_structure(window, cx);
        self.sync_schema_edit(cx);
        if let Some(view) = self.schema_edit_shown() {
            return view.into_any_element();
        }
        if self.show_structure
            && let Some(view) = &self.structure
        {
            return view.clone().into_any_element();
        }
        if let Some(data) = self.incoming_details.take() {
            let focused = self.root.contains_focused(window, cx);
            let view = cx.new(|cx| crate::object_details::DetailsView::new(data, window, cx));
            self.details_events = Some(cx.subscribe_in(&view, window, |this, _, _, window, cx| {
                this.show_details = false;
                this.previous_focus = None;
                window.focus(&this.list, cx);
                cx.notify();
            }));
            if focused {
                window.focus(&view.read(cx).focus(cx), cx);
            }
            self.details = Some(view);
            self.show_details = true;
        }
        if self.show_details
            && let Some(view) = &self.details
        {
            return view.clone().into_any_element();
        }

        let selected = self
            .visible
            .get(self.selected)
            .and_then(|i| self.catalog.as_ref()?.rows.get(*i));
        let details = selected
            .map(|row| {
                format!(
                    "{}\n{}\n{}",
                    row.kind.label(),
                    row.qualified(),
                    row.entry.comment.as_deref().unwrap_or("")
                )
            })
            .unwrap_or_default();
        let properties: Vec<(SharedString, Option<SharedString>)> = selected
            .map(|row| {
                vec![
                    // The list shows the readable name; this is the exact
                    // quoted identity that Copy identity copies.
                    ("Identity".into(), Some(row.qualified().into())),
                ]
                .into_iter()
                // The row shows a comment's first line; the full text
                // appears here only when there is one.
                .chain(
                    row.entry
                        .comment
                        .clone()
                        .filter(|comment| !comment.is_empty())
                        .map(|comment| ("Comment".into(), Some(comment.into()))),
                )
                .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let truncated = self
            .catalog
            .as_ref()
            .map(|catalog| {
                catalog
                    .truncated
                    .iter()
                    .map(|group| {
                        format!(
                            "{}: {}",
                            group.schema.as_deref().unwrap_or("cluster"),
                            group.kind
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        div()
            .id("catalog-tool")
            .role(Role::Group)
            .aria_label("PostgreSQL objects")
            .track_focus(&self.root)
            .flex()
            .flex_col()
            .size_full()
            .bg(crate::style::bg())
            .text_color(crate::style::text())
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.show_object_ddl
                    && this
                        .object_ddl
                        .as_ref()
                        .is_some_and(|view| view.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                if this.show_table_ddl
                    && this
                        .table_ddl
                        .as_ref()
                        .is_some_and(|view| view.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                if this.show_schema_alter
                    && this
                        .schema_alter
                        .as_ref()
                        .is_some_and(|view| view.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                if this.show_maintenance
                    && this
                        .maintenance
                        .as_ref()
                        .is_some_and(|view| view.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                if this.show_sequence
                    && this
                        .sequence
                        .as_ref()
                        .is_some_and(|view| view.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                if this.show_schema
                    && this
                        .schema
                        .as_ref()
                        .is_some_and(|schema| schema.read(cx).contains_focus(window, cx))
                {
                    return;
                }
                let modifiers = &event.keystroke.modifiers;
                if this.search.focus_handle(cx).is_focused(window)
                    && this
                        .search
                        .update(cx, |editor, cx| editor.marked_text_range(window, cx))
                        .is_some()
                {
                    return;
                }

                if event.keystroke.key == "tab"
                    && !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                {
                    // Tab leaves an open menu; it never strands focus there.
                    this.menu = None;
                    // Visual order: search, row actions, the menu, session
                    // controls, then the list.
                    let handles = std::iter::once(this.search.focus_handle(cx))
                        .chain(
                            [
                                (3, Action::Search),
                                (6, Action::Clear),
                                (4, Action::Open),
                                (11, Action::Structure),
                                (7, Action::Describe),
                                (5, Action::Copy),
                            ]
                            .into_iter()
                            .filter(|(_, action)| this.enabled(*action))
                            .map(|(index, _)| this.buttons[index].clone()),
                        )
                        .chain(this.menu_enabled(cx).then(|| this.menu_trigger.clone()))
                        .chain(
                            [
                                (0, Action::Connect),
                                (2, Action::Cancel),
                                (1, Action::Refresh),
                            ]
                            .into_iter()
                            .filter(|(_, action)| this.enabled(*action))
                            .map(|(index, _)| this.buttons[index].clone()),
                        )
                        .chain(std::iter::once(this.list.clone()))
                        .collect::<Vec<_>>();
                    let current = handles.iter().position(|focus| focus.is_focused(window));
                    let next = if modifiers.shift {
                        current.map_or(handles.len() - 1, |i| {
                            (i + handles.len() - 1) % handles.len()
                        })
                    } else {
                        current.map_or(0, |i| (i + 1) % handles.len())
                    };
                    window.focus(&handles[next], cx);
                    cx.stop_propagation();
                    return;
                }
                if this.search.focus_handle(cx).is_focused(window)
                    && event.keystroke.key == "enter"
                    && this
                        .search
                        .update(cx, |editor, cx| editor.marked_text_range(window, cx))
                        .is_none()
                {
                    this.filter(cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if !this.list.is_focused(window)
                    || modifiers.control
                    || modifiers.alt
                    || modifiers.platform
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "down" => {
                        this.selected =
                            (this.selected + 1).min(this.visible.len().saturating_sub(1))
                    }
                    "up" => this.selected = this.selected.saturating_sub(1),
                    "home" => this.selected = 0,
                    "end" => this.selected = this.visible.len().saturating_sub(1),
                    "enter" => this.activate(Action::Open, window, cx),
                    _ => return,
                }
                this.scroll
                    .scroll_to_item(this.selected, gpui::ScrollStrategy::Center);
                cx.notify();
                cx.stop_propagation();
            }))
            .child(
                // Find and inspect: search, then the actions on the selected
                // object; session controls at the right.
                crate::ui::toolbar()
                    .child(
                        crate::ui::field()
                            .w(px(CATALOG_SEARCH))
                            .child(div().flex_1().min_w_0().child(self.accessible.clone())),
                    )
                    .child(self.button(3, "Search", Action::Search, cx))
                    .child(self.button(6, "Clear", Action::Clear, cx))
                    .child(crate::ui::separator())
                    .child(self.button(4, "Open", Action::Open, cx))
                    .child(self.button(11, "Structure", Action::Structure, cx))
                    .child(self.button(7, "Describe", Action::Describe, cx))
                    .child(self.button(5, "Copy identity", Action::Copy, cx))
                    .child(crate::ui::grow())
                    // Drafts and tools live in one menu; a session control
                    // shows only while it applies.
                    .child(self.menu_button(cx))
                    .child(crate::ui::separator())
                    // With nothing loaded, Connect is the page's primary
                    // action in the empty state instead.
                    .when(self.controls.is_none() && self.catalog.is_some(), |bar| {
                        bar.child(self.button(0, "Connect", Action::Connect, cx))
                    })
                    .when(self.controls.is_some() && self.busy, |bar| {
                        bar.child(self.button(2, "Cancel", Action::Cancel, cx))
                    })
                    .child(self.button(1, "Refresh", Action::Refresh, cx)),
            )
            .children(self.render_menu(cx))
            .children(self.schema_edit_banner(cx))
            .when(!truncated.is_empty(), |root| {
                root.child(
                    div()
                        .id("catalog-truncation")
                        .role(Role::Label)
                        .aria_label(format!("Truncated groups: {truncated}"))
                        .max_h(px(80.))
                        .overflow_y_scroll()
                        .px(px(crate::style::INSET_BAR))
                        .py(px(crate::style::S2))
                        .text_size(px(crate::style::FONT_SMALL))
                        .text_color(crate::style::warn())
                        .child(format!("Truncated: {truncated}")),
                )
            })
            .child(
                div()
                    .id("catalog-list")
                    .role(Role::ListBox)
                    .aria_label(format!(
                        "{} matching objects; arrows select, Enter opens",
                        self.visible.len()
                    ))
                    .aria_value(details.clone())
                    .track_focus(&self.list)
                    .tab_stop(true)
                    .tab_index(0)
                    .flex_1()
                    .min_h_0()
                    .child(if self.catalog.is_none() {
                        self.empty_list(cx)
                    } else {
                        div()
                            .size_full()
                            .flex()
                            .flex_col()
                            .child(crate::ui::data_table_header(&catalog_columns()))
                            .child(
                                div().flex_1().min_h_0().child(
                                    uniform_list(
                                        "catalog-rows",
                                        self.visible.len(),
                                        cx.processor(
                                            |this, range: std::ops::Range<usize>, window, cx| {
                                                let focused = this.list.is_focused(window);
                                                range
                                                    .map(|position| {
                                                        let index = this.visible[position];
                                                        let row =
                                                            &this.catalog.as_ref().unwrap().rows
                                                                [index];
                                                        let label = row.label();
                                                        let selected = position == this.selected;
                                                        let (icon, color) = row_icon(row.kind);
                                                        let columns = catalog_columns();
                                                        let item = crate::ui::data_table_row(
                                                            ("catalog-object", index),
                                                            [
                                                                crate::ui::data_cell_with_icon(
                                                                    &columns[0],
                                                                    icon,
                                                                    color,
                                                                    display_name(row).into(),
                                                                ),
                                                                crate::ui::data_cell(
                                                                    &columns[1],
                                                                    row.schema
                                                                        .clone()
                                                                        .map(Into::into),
                                                                )
                                                                .text_color(crate::style::dim()),
                                                                crate::ui::data_cell(
                                                                    &columns[2],
                                                                    Some(row.kind.label().into()),
                                                                )
                                                                .text_color(crate::style::dim()),
                                                                crate::ui::data_cell(
                                                                    &columns[3],
                                                                    row.entry
                                                                        .comment
                                                                        .as_deref()
                                                                        .filter(|comment| {
                                                                            !comment.is_empty()
                                                                        })
                                                                        .map(|comment| {
                                                                            one_line(comment).into()
                                                                        }),
                                                                )
                                                                .text_color(crate::style::dim()),
                                                            ],
                                                            selected,
                                                            focused,
                                                        )
                                                        .role(Role::ListBoxOption)
                                                        .aria_label(label)
                                                        .aria_selected(selected)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, window, cx| {
                                                                this.selected = position;
                                                                window.focus(&this.list, cx);
                                                                cx.notify();
                                                            },
                                                        ));
                                                        // A full-width column parent, so the
                                                        // row and its highlight span the list.
                                                        div().w_full().flex().flex_col().child(item)
                                                    })
                                                    .collect()
                                            },
                                        ),
                                    )
                                    .track_scroll(&self.scroll)
                                    .h_full(),
                                ),
                            )
                            .into_any_element()
                    }),
            )
            .when(!properties.is_empty(), |root| {
                root.child(
                    div()
                        .id("catalog-selection")
                        .role(Role::Label)
                        .aria_label(details.clone())
                        .flex_none()
                        .max_h(px(140.))
                        .overflow_y_scroll()
                        .px(px(crate::style::INSET_CONTENT))
                        .py(px(crate::style::S4))
                        .border_t_1()
                        .border_color(crate::style::line_soft())
                        .child(crate::ui::property_list(properties.clone())),
                )
            })
            .child(
                crate::ui::status_line().child(
                    div()
                        .id("catalog-status")
                        .role(Role::Label)
                        .aria_label(self.status.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(self.status.clone()),
                ),
            )
            .when_some(
                self.object_ddl.clone().filter(|_| self.show_object_ddl),
                |root, view| root.child(div().h(px(360.)).flex_shrink_0().child(view)),
            )
            .when_some(
                self.table_ddl.clone().filter(|_| self.show_table_ddl),
                |root, view| root.child(div().h(px(330.)).flex_shrink_0().child(view)),
            )
            .when_some(
                self.schema_alter.clone().filter(|_| self.show_schema_alter),
                |root, view| root.child(div().h(px(330.)).flex_shrink_0().child(view)),
            )
            .when_some(
                self.maintenance.clone().filter(|_| self.show_maintenance),
                |root, view| root.child(div().h(px(330.)).flex_shrink_0().child(view)),
            )
            .when_some(
                self.sequence.clone().filter(|_| {
                    self.show_sequence
                        && !self.show_table_ddl
                        && !self.show_maintenance
                        && !self.show_schema
                }),
                |root, view| root.child(div().h(px(330.)).flex_shrink_0().child(view)),
            )
            .when_some(
                self.schema.clone().filter(|_| self.show_schema),
                |root, view| root.child(div().h(px(330.)).flex_shrink_0().child(view)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;

    #[test]
    fn a_comment_cell_is_one_bounded_line() {
        assert_eq!(one_line("short"), "short");
        assert_eq!(one_line(""), "");
        // A later line or an over-long first line is marked as cut.
        assert_eq!(one_line("first\nsecond"), "first…");
        let long = one_line(&"é".repeat(500));
        assert_eq!(long.chars().count(), 201);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn every_kind_has_an_icon_and_only_the_comment_column_flexes() {
        use crate::catalog::Kind;
        for kind in [Kind::Role, Kind::Tablespace, Kind::EventTrigger] {
            assert_ne!(row_icon(kind).0, "icons/circle.svg");
        }
        let columns = catalog_columns();
        let flexible = columns
            .iter()
            .filter(|column| matches!(column.track, crate::ui::Track::Flex))
            .count();
        assert_eq!(flexible, 1);
        assert!(matches!(columns[3].track, crate::ui::Track::Flex));
    }
}
