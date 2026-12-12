use super::*;
use crate::{style, ui};
use gpui::{AnyElement, Div, MouseButton, Role, SharedString, accesskit::Action as Ax, div, px};
use model::{key_label, namespace_label};

// Share widths between headings and cells. Keep room for an editable
// type and default in a narrow window, including the longest key roles.
struct Widths {
    compact: bool,
    key: f32,
    nullable: f32,
    default: f32,
    actions: f32,
    min: f32,
}
impl Widths {
    fn new(db: Dialect, window: &Window) -> Self {
        let compact = window.viewport_size().width < px(840.);
        let key = match (db, compact) {
            (Dialect::Cassandra, _) => 100.,
            (Dialect::ClickHouse, true) => 80.,
            (_, true) => 60.,
            _ => 103.,
        };
        let nullable = if compact { 47. } else { 60. };
        let default = if db == Dialect::Cassandra {
            0.
        } else if compact {
            132.
        } else {
            214.
        };
        let actions = if compact { 64. } else { 102. };
        let min = NUMBER + key + nullable + default + actions + if compact { 188. } else { 280. };
        Self {
            compact,
            key,
            nullable,
            default,
            actions,
            min,
        }
    }
}
const NUMBER: f32 = 36.;

fn cell(width: f32) -> Div {
    let base = div()
        .flex()
        .items_center()
        .min_w_0()
        .px(px(style::S2))
        .py(px(style::S1))
        .border_r_1()
        .border_color(style::line_soft());
    if width == 0. {
        base.flex_1()
    } else {
        base.flex_none().w(px(width))
    }
}
fn line(widths: &Widths) -> Div {
    div()
        .flex_none()
        .flex()
        .w_full()
        .min_w(px(widths.min))
        .border_b_1()
        .border_color(style::line_soft())
}
impl Designer {
    fn field(&self, input: &Input, window: &Window, cx: &App) -> Div {
        let field = input.field.clone();
        ui::field()
            .relative()
            .min_w_0()
            .flex_1()
            .when(field.focus_handle(cx).is_focused(window), |d| {
                d.border_color(style::focus_ring())
            })
            .child(self.navigation.target(move |cx| field.focus_handle(cx)))
            .child(div().flex_1().min_w_0().child(input.field.clone()))
    }
    fn button(&self, action: Action, label: &str, enabled: bool, cx: &Context<Self>) -> AnyElement {
        let id = SharedString::from(format!("create-{action:?}"));
        let title = SharedString::from(label.to_owned());
        let button = match action {
            Action::Open => ui::button(id, title, ui::Variant::Primary, enabled),
            Action::Cancel => ui::button(id, title, ui::Variant::Ghost, enabled),
            _ => ui::tool_button(id, title, None, enabled, matches!(action, Action::Add)),
        };
        if !enabled {
            return button.into_any_element();
        }
        let focus = self
            .buttons
            .borrow_mut()
            .entry(action)
            .or_insert_with(|| cx.focus_handle())
            .clone();
        let weak = cx.weak_entity();
        let description = match action {
            Action::Key(i) => format!("Column {} key, {label}", i + 1),
            Action::Null(i) => format!("Column {} allows NULL, {label}", i + 1),
            Action::Default(i) => format!("Column {} default, {label}", i + 1),
            Action::Up(i) => format!("Move column {} up", i + 1),
            Action::Remove(i) => format!("Remove column {}", i + 1),
            _ => label.to_owned(),
        };
        button
            .aria_label(description)
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .relative()
            .child(self.navigation.target(move |_| focus.clone()))
            .on_click(cx.listener(move |this, _, window, cx| this.activate(action, window, cx)))
            .on_a11y_action(Ax::Click, move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.activate(action, window, cx));
            })
            .into_any_element()
    }

    fn column(
        &self,
        i: usize,
        row: &Row,
        widths: &Widths,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let options = row.options;
        let db = self.target.dialect;
        line(widths)
            .child(
                cell(NUMBER)
                    .justify_center()
                    .text_color(style::dim())
                    .child((i + 1).to_string()),
            )
            .child(cell(0.).child(self.field(&row.name, window, cx)))
            .child(cell(0.).child(self.field(&row.ty, window, cx)))
            .child(cell(widths.key).child(self.button(
                Action::Key(i),
                key_label(options.key),
                true,
                cx,
            )))
            .child(cell(widths.nullable).child(self.button(
                Action::Null(i),
                if options.nullable { "Yes" } else { "No" },
                options.allows_null_toggle(db),
                cx,
            )))
            .when(db != Dialect::Cassandra, |line| {
                line.child(
                    cell(widths.default)
                        .child(self.button(Action::Default(i), options.initial.label(), true, cx))
                        .when(options.initial.takes_input(), |d| {
                            d.child(self.field(&row.value, window, cx))
                        }),
                )
            })
            .child(
                cell(widths.actions)
                    .child(self.button(Action::Up(i), "↑", i > 0, cx))
                    .child(self.button(
                        Action::Remove(i),
                        if widths.compact { "×" } else { "Remove" },
                        self.rows.len() > 1,
                        cx,
                    )),
            )
    }

    fn key_summary(&self, cx: &App) -> String {
        let mut groups = Vec::new();
        for (role, title) in [
            (Key::Primary, "Primary key"),
            (Key::Partition, "Partition"),
            (Key::Clustering, "Clustering"),
            (Key::Sorting, "Sort"),
        ] {
            let names = self
                .rows
                .iter()
                .filter(|r| r.options.key == role)
                .map(|r| {
                    r.name
                        .text(cx)
                        .ok()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "?".to_owned())
                })
                .collect::<Vec<_>>();
            if !names.is_empty() {
                groups.push(format!("{title} · {}", names.join(", ")))
            }
        }
        if groups.is_empty() {
            match self.target.dialect {
                Dialect::ClickHouse => "Unsorted MergeTree".into(),
                Dialect::Cassandra => "Choose a partition key".into(),
                _ => "No primary key".into(),
            }
        } else {
            groups.join("    ")
        }
    }
}

impl Render for Designer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let db = self.target.dialect;
        let widths = &Widths::new(db, window);
        let header = ui::toolbar()
            .child(
                div()
                    .text_size(px(style::FONT_TITLE))
                    .text_color(style::text())
                    .child("Create table"),
            )
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(format!("{}  /  {}", self.target.engine, self.target.name)),
            )
            .when(self.target.read_only, |d| d.child("Read-only"))
            .child(ui::env_tag(self.target.environment));
        let count = self.rows.len();
        let names = ui::toolbar()
            .on_children_prepainted(self.navigation.start_scroll_region())
            .child(namespace_label(db))
            .child(self.field(&self.namespace, window, cx))
            .child("Table")
            .child(self.field(&self.name, window, cx))
            .child(self.button(Action::Add, "+ Column", count < 1024, cx))
            .when(!widths.compact, |d| {
                d.child(if count == 1 {
                    "1 column".to_owned()
                } else {
                    format!("{count} columns")
                })
            });
        let headings = line(widths)
            .bg(style::panel())
            .text_color(style::dim())
            .child(cell(NUMBER).justify_center().child("#"))
            .child(cell(0.).child("Name"))
            .child(cell(0.).child("Type"))
            .child(cell(widths.key).child(if db == Dialect::Cassandra {
                "Role"
            } else {
                "Key"
            }))
            .child(cell(widths.nullable).child("Null"))
            .when(db != Dialect::Cassandra, |line| {
                line.child(cell(widths.default).child("Default"))
            })
            .child(cell(widths.actions));
        let grid = div()
            .on_children_prepainted(self.navigation.end_scroll_region())
            .id("design-columns")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .track_scroll(&self.navigation.scroll)
            .overflow_scroll()
            .child(headings)
            .children(
                self.rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| self.column(i, r, widths, window, cx)),
            );
        let footer = ui::toolbar()
            .bg(style::panel())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(self.key_summary(cx)),
            )
            .child(self.button(Action::Cancel, "Cancel", true, cx))
            .child(self.button(Action::Open, "Open SQL", true, cx));
        div()
            .id("table-designer")
            .role(Role::Dialog)
            .aria_label("Create table")
            .size_full()
            .flex()
            .flex_col()
            .bg(style::bg())
            .text_color(style::text())
            .text_size(px(style::FONT))
            .capture_key_down(cx.listener(Self::key))
            .child(
                div()
                    .on_children_prepainted(self.navigation.begin())
                    .id("designer-titlebar")
                    .flex_none()
                    .h(px(style::BAR))
                    .on_mouse_down(MouseButton::Left, |event, window, _| {
                        if event.click_count == 2 {
                            window.titlebar_double_click()
                        } else {
                            window.start_window_move()
                        }
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .max_w(px(1060.))
                    .mx_auto()
                    .px(px(style::S6))
                    .pb(px(style::S6))
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(names)
                    .child(grid)
                    .when_some(self.error.clone(), |root, error| {
                        root.child(ui::error_banner("design-error", error))
                    })
                    .child(footer),
            )
    }
}
