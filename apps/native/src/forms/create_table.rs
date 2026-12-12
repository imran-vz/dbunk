//! Column-grid draft. The workspace owns the connection and creates an
//! editable query only after the offline generator validates every row.
mod model;
mod render;
#[cfg(feature = "headless-verification")]
pub(crate) mod verify;
use super::navigation::Navigation;
use crate::bounded_field::{Changed, Field};
use dbunk_lib::backend::{
    DevelopmentEnvironment,
    structure_diff::{
        Dialect,
        create::{Key, Table},
    },
};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent, Subscription, Window,
    prelude::*,
};
use model::{Options, seed};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub id: String,
    pub name: String,
    pub engine: String,
    pub environment: DevelopmentEnvironment,
    pub read_only: bool,
    pub dialect: Dialect,
    pub namespace: String,
}
pub(crate) enum Event {
    Open { namespace: String, sql: String },
    Cancel,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Action {
    Add,
    Remove(usize),
    Up(usize),
    Key(usize),
    Null(usize),
    Default(usize),
    Open,
    Cancel,
}

// Each cell editor trims its history at 64 KiB. Charge the shared workspace
// before allocating three editors, their handles and a row's scratch space.
const ROW_BYTES: usize = 256 * 1024;
const WORKSPACE_BYTES: usize = 128 * 1024 * 1024;
struct Lease(Rc<Cell<usize>>);
impl Lease {
    fn reserve(budget: &Rc<Cell<usize>>) -> Result<Self, &'static str> {
        if budget.get() > WORKSPACE_BYTES - ROW_BYTES {
            return Err("Clear a retained result to make room for more columns");
        }
        budget.set(budget.get() + ROW_BYTES);
        Ok(Self(budget.clone()))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(ROW_BYTES))
    }
}

struct Input {
    field: Entity<Field>,
    _events: Subscription,
}
impl Input {
    fn new(
        label: &'static str,
        limit: usize,
        text: String,
        window: &mut Window,
        cx: &mut Context<Designer>,
    ) -> Self {
        let field = cx.new(|cx| Field::new(label, limit, false, text, window, cx));
        let events = cx.subscribe(&field, |this, _, _: &Changed, cx| {
            this.error = None;
            cx.notify();
        });
        Self {
            field,
            _events: events,
        }
    }
    fn text(&self, cx: &App) -> Result<String, &'static str> {
        self.field.read(cx).value(cx)
    }
    fn composing(&self, window: &mut Window, cx: &mut App) -> bool {
        self.field
            .update(cx, |field, cx| field.composing(window, cx))
    }
}

struct Row {
    name: Input,
    ty: Input,
    value: Input,
    options: Options,
    _lease: Lease,
}

pub(crate) struct Designer {
    target: Target,
    namespace: Input,
    name: Input,
    rows: Vec<Row>,
    buttons: RefCell<HashMap<Action, FocusHandle>>,
    navigation: Navigation,
    error: Option<String>,
    fields_lease: Lease,
}
impl EventEmitter<Event> for Designer {}
impl Designer {
    pub fn open(
        target: Target,
        budget: &Rc<Cell<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>, &'static str> {
        let fields_lease = Lease::reserve(budget)?;
        let row = Lease::reserve(budget)?;
        Ok(cx.new(|cx| {
            let namespace = Input::new(
                model::namespace_label(target.dialect),
                1024,
                target.namespace.clone(),
                window,
                cx,
            );
            let name = Input::new("Table name", 1024, String::new(), window, cx);
            let mut this = Self {
                target,
                namespace,
                name,
                rows: Vec::new(),
                buttons: RefCell::default(),
                navigation: Navigation::default(),
                error: None,
                fields_lease,
            };
            this.add(true, row, window, cx);
            this
        }))
    }
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        let field = if self.target.namespace.is_empty() {
            &self.namespace
        } else {
            &self.name
        };
        window.focus(&field.field.focus_handle(cx), cx);
    }
    pub fn refuse(&mut self, error: &str, cx: &mut Context<Self>) {
        self.error = Some(error.into());
        cx.notify();
    }
    fn add(&mut self, first: bool, lease: Lease, window: &mut Window, cx: &mut Context<Self>) {
        let (ty, options) = seed(self.target.dialect, first);
        let name = Input::new(
            "Column name",
            1024,
            if first { "id".into() } else { String::new() },
            window,
            cx,
        );
        if !first {
            window.focus(&name.field.focus_handle(cx), cx);
        }
        self.rows.push(Row {
            name,
            ty: Input::new("Data type", 128, ty.into(), window, cx),
            value: Input::new("Default value", 4096, String::new(), window, cx),
            options,
            _lease: lease,
        });
        if !first {
            self.reveal(self.rows.len() - 1)
        }
    }

    fn reveal(&self, index: usize) {
        let scroll = &self.navigation.scroll;
        let mut offset = scroll.offset();
        offset.x = gpui::px(0.);
        scroll.set_offset(offset);
        // The column headings precede the grid rows.
        scroll.scroll_to_item(index + 1);
    }
    fn composing(&self, window: &mut Window, cx: &mut App) -> bool {
        [&self.name, &self.namespace]
            .into_iter()
            .chain(self.rows.iter().flat_map(|r| [&r.name, &r.ty, &r.value]))
            .any(|input| {
                input.field.focus_handle(cx).is_focused(window) && input.composing(window, cx)
            })
    }
    fn submit(&self, cx: &App) -> Result<Event, String> {
        let mut table = Table {
            dialect: self.target.dialect,
            namespace: self.namespace.text(cx)?,
            name: self.name.text(cx)?,
            columns: Vec::new(),
        };
        for row in &self.rows {
            table.columns.push(row.options.column(
                row.name.text(cx)?,
                row.ty.text(cx)?,
                row.value.text(cx)?,
            ));
        }
        let sql = table.statement()?;
        Ok(Event::Open {
            namespace: table.namespace,
            sql,
        })
    }
    fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.composing(window, cx) {
            return;
        }
        self.error = None;
        let db = self.target.dialect;
        match action {
            Action::Cancel => cx.emit(Event::Cancel),
            Action::Open => match self.submit(cx) {
                Ok(event) => cx.emit(event),
                Err(error) => self.error = Some(error),
            },
            Action::Add if self.rows.len() < 1024 => match Lease::reserve(&self.fields_lease.0) {
                Ok(lease) => self.add(false, lease, window, cx),
                Err(reason) => self.refuse(reason, cx),
            },
            Action::Remove(i) if self.rows.len() > 1 && i < self.rows.len() => {
                self.rows.remove(i);
                let next = i.min(self.rows.len() - 1);
                window.focus(&self.rows[next].name.field.focus_handle(cx), cx);
                self.reveal(next);
            }
            Action::Up(i) if i > 0 && i < self.rows.len() => {
                self.rows.swap(i, i - 1);
                window.focus(&self.rows[i - 1].name.field.focus_handle(cx), cx);
                self.reveal(i - 1);
            }
            Action::Key(i) => self.rows[i].options.cycle_key(db),
            Action::Null(i) if self.rows[i].options.allows_null_toggle(db) => {
                self.rows[i].options.nullable = !self.rows[i].options.nullable;
            }
            Action::Default(i) => {
                let row = &mut self.rows[i];
                row.options.cycle_default(db);
                if row.options.initial.takes_input() {
                    window.focus(&row.value.field.focus_handle(cx), cx)
                }
            }
            _ => {}
        }
        cx.notify();
    }
    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if !matches!(key, "tab" | "escape" | "enter" | "space") || self.composing(window, cx) {
            return;
        }
        match key {
            "escape" => self.activate(Action::Cancel, window, cx),
            "tab" => self
                .navigation
                .advance(event.keystroke.modifiers.shift, window, cx),
            _ if !event.keystroke.modifiers.modified() => {
                let Some(action) = self
                    .buttons
                    .borrow()
                    .iter()
                    .find_map(|(action, focus)| focus.is_focused(window).then_some(*action))
                else {
                    return;
                };
                self.activate(action, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}
