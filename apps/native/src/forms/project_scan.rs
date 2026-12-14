//! Add connections found in a project folder's env files. The folder is
//! chosen in the system panel and read once by the backend scan; nothing is
//! saved until the user picks rows and confirms. Passwords stay inside the
//! backend report and are never shown, logged or put in an editor.
use super::navigation::Navigation;
use crate::{controller::Host, style, ui};
use dbunk_lib::backend::{
    DevelopmentConnectionOrganization, DevelopmentEnvironment,
    project_scan::{self, Candidate, Report, Status},
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, KeyDownEvent, MouseButton,
    PathPromptOptions, Role, SharedString, Task, Window,
    accesskit::{Action as Ax, Toggled},
    div,
    prelude::*,
    px,
};
use std::{cell::RefCell, collections::HashMap, sync::Arc};

pub(crate) enum Event {
    /// At least one connection was saved; the sidebar must reload.
    Saved,
    Cancel,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Action {
    Choose,
    Select(usize),
    Environment(usize),
    ReadOnly(usize),
    Add,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Row {
    selected: bool,
    environment: DevelopmentEnvironment,
    read_only: bool,
    saved: bool,
}

/// Ready rows start selected. Production starts read-only.
fn initial_rows(report: &Report) -> Vec<Row> {
    report
        .candidates
        .iter()
        .map(|candidate| Row {
            selected: candidate.status == Status::Ready,
            environment: candidate.environment,
            read_only: candidate.environment == DevelopmentEnvironment::Production,
            saved: false,
        })
        .collect()
}

fn next_environment(environment: DevelopmentEnvironment) -> DevelopmentEnvironment {
    use DevelopmentEnvironment::*;
    match environment {
        Development => Test,
        Test => Staging,
        Staging => Production,
        Production => Development,
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn summary(report: &Report, rows: &[Row]) -> String {
    if report.candidates.is_empty() {
        return match report.files {
            0 => "No .env files in this folder".into(),
            files => format!("No database URLs in {}", plural(files, "file", "files")),
        };
    }
    let selected = rows.iter().filter(|row| row.selected).count();
    format!(
        "{} in {} · {selected} selected{}",
        plural(report.candidates.len(), "database", "databases"),
        plural(report.files, "file", "files"),
        if report.truncated {
            " · stopped at the scan limit"
        } else {
            ""
        }
    )
}

fn status_badge(status: Status) -> Option<&'static str> {
    match status {
        Status::Ready => None,
        Status::Private => Some("Private address"),
        Status::Duplicate => Some("Duplicate"),
        Status::Unsupported => Some("Not supported"),
    }
}

/// What the footer says after a save pass: every failure by connection name.
fn save_outcome(saved: usize, failures: &[(String, String)]) -> Option<String> {
    let (name, error) = failures.first()?;
    let more = match failures.len() - 1 {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    Some(format!(
        "Added {saved}. {name}{more} could not be saved: {error}"
    ))
}

pub(crate) struct ProjectScan {
    host: Arc<Host>,
    /// Sidebar project the new connections join; empty for none.
    project: String,
    report: Option<Report>,
    rows: Vec<Row>,
    buttons: RefCell<HashMap<Action, FocusHandle>>,
    navigation: Navigation,
    focus: FocusHandle,
    busy: bool,
    saved: usize,
    error: Option<String>,
    task: Option<Task<()>>,
}
impl EventEmitter<Event> for ProjectScan {}

impl ProjectScan {
    pub fn open(
        host: Arc<Host>,
        project: String,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let mut this = Self {
                host,
                project,
                report: None,
                rows: Vec::new(),
                buttons: RefCell::default(),
                navigation: Navigation::default(),
                focus: cx.focus_handle(),
                busy: false,
                saved: 0,
                error: None,
                task: None,
            };
            this.choose(window, cx);
            this
        })
    }

    /// The dialog over a finished scan, without the folder panel.
    #[cfg(feature = "headless-verification")]
    pub(super) fn show(
        host: Arc<Host>,
        project: String,
        report: Report,
        cx: &mut App,
    ) -> Entity<Self> {
        cx.new(|cx| Self {
            host,
            project,
            rows: initial_rows(&report),
            report: Some(report),
            buttons: RefCell::default(),
            navigation: Navigation::default(),
            focus: cx.focus_handle(),
            busy: false,
            saved: 0,
            error: None,
            task: None,
        })
    }

    /// Selected rows, saved rows, the last error and whether a save runs.
    #[cfg(feature = "headless-verification")]
    pub(super) fn progress(&self) -> (usize, usize, Option<String>, bool) {
        (
            self.rows.iter().filter(|row| row.selected).count(),
            self.saved,
            self.error.clone(),
            self.busy,
        )
    }

    #[cfg(feature = "headless-verification")]
    pub(super) fn press_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate(Action::Add, window, cx);
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(if self.saved > 0 {
            Event::Saved
        } else {
            Event::Cancel
        });
    }

    fn choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Scan".into()),
        });
        self.busy = true;
        self.error = None;
        let runtime = self.host.runtime.clone();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(paths))) if paths.len() == 1 => runtime
                    .spawn_blocking(move || project_scan::scan(&paths[0]))
                    .await
                    .unwrap_or_else(|_| Err("Could not scan the folder".into()))
                    .map(Some),
                Ok(Ok(_)) => Ok(None),
                _ => Err("Could not choose a folder".into()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(Some(report)) => {
                        this.rows = initial_rows(&report);
                        this.report = Some(report);
                        this.buttons.borrow_mut().clear();
                        window.focus(&this.focus, cx);
                    }
                    // Dismissing the first panel leaves nothing to show.
                    Ok(None) if this.report.is_none() => this.close(cx),
                    Ok(None) => {}
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let Some(report) = &self.report else {
            return;
        };
        let organization = DevelopmentConnectionOrganization {
            folder: String::new(),
            is_favorite: false,
            color: String::new(),
            project: self.project.clone(),
        };
        let jobs: Vec<_> = report
            .candidates
            .iter()
            .zip(&self.rows)
            .enumerate()
            .filter(|(_, (_, row))| row.selected && !row.saved)
            .filter_map(|(index, (candidate, row))| {
                let connection = candidate.connection(row.environment, row.read_only)?;
                Some((index, candidate.name.clone(), connection))
            })
            .collect();
        if jobs.is_empty() {
            return;
        }
        self.busy = true;
        self.error = None;
        let backend = self.host.backend.clone();
        let work = self.host.runtime.spawn(async move {
            let mut results = Vec::with_capacity(jobs.len());
            // One at a time: each save commits metadata and credentials
            // together, and a failure must not hide which row it was.
            for (index, name, connection) in jobs {
                let result = backend
                    .save_engine_with_credentials(
                        None,
                        connection.settings,
                        connection.password,
                        connection.secondary_password,
                        organization.clone(),
                    )
                    .await
                    .map(|_| ());
                results.push((index, name, result));
            }
            results
        });
        self.task = Some(cx.spawn(async move |this, cx| {
            let results = work.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                let mut failures = Vec::new();
                for (index, name, result) in results {
                    match result {
                        Ok(()) => {
                            this.saved += 1;
                            if let Some(row) = this.rows.get_mut(index) {
                                row.saved = true;
                                row.selected = false;
                            }
                        }
                        Err(error) => failures.push((name, error)),
                    }
                }
                this.error = save_outcome(this.saved, &failures);
                if this.error.is_none() && this.saved > 0 {
                    cx.emit(Event::Saved);
                } else if this.error.is_none() {
                    this.error = Some("Nothing was saved. Try again".into());
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn activate(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let selectable = |this: &Self, index: usize| {
            this.report
                .as_ref()
                .and_then(|report| report.candidates.get(index))
                .is_some_and(Candidate::selectable)
                && this.rows.get(index).is_some_and(|row| !row.saved)
        };
        match action {
            Action::Cancel => self.close(cx),
            Action::Choose => self.choose(window, cx),
            Action::Add => self.add(cx),
            Action::Select(index) if selectable(self, index) => {
                self.rows[index].selected = !self.rows[index].selected;
            }
            Action::Environment(index) if selectable(self, index) => {
                let row = &mut self.rows[index];
                row.environment = next_environment(row.environment);
                row.read_only = row.environment == DevelopmentEnvironment::Production;
            }
            Action::ReadOnly(index) if selectable(self, index) => {
                self.rows[index].read_only = !self.rows[index].read_only;
            }
            _ => {}
        }
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => self.activate(Action::Cancel, window, cx),
            "tab" => self
                .navigation
                .advance(event.keystroke.modifiers.shift, window, cx),
            "enter" | "space" if !event.keystroke.modifiers.modified() => {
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

    /// Focus, keyboard target, click and AX action for one control.
    fn wire(
        &self,
        action: Action,
        control: gpui::Stateful<gpui::Div>,
        label: String,
        toggled: Option<bool>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let focus = self
            .buttons
            .borrow_mut()
            .entry(action)
            .or_insert_with(|| cx.focus_handle())
            .clone();
        let weak = cx.weak_entity();
        control
            .when(toggled.is_some(), |control| control.role(Role::CheckBox))
            .aria_label(label)
            .track_focus(&focus)
            .tab_index(0)
            .tab_stop(true)
            .relative()
            .child(self.navigation.target(move |_| focus.clone()))
            .when_some(toggled, |control, on| {
                control.a11y_synthetic_children(move |builder| {
                    builder.parent_node().set_toggled(Toggled::from(on));
                })
            })
            .on_click(cx.listener(move |this, _, window, cx| this.activate(action, window, cx)))
            .on_a11y_action(Ax::Click, move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.activate(action, window, cx));
            })
            .into_any_element()
    }

    fn button(
        &self,
        action: Action,
        label: &str,
        variant: ui::Variant,
        enabled: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = SharedString::from(format!("scan-{action:?}"));
        let button = ui::button(id, label.to_owned(), variant, enabled);
        if !enabled {
            return button.into_any_element();
        }
        self.wire(action, button, label.to_owned(), None, cx)
    }

    fn candidate(
        &self,
        index: usize,
        candidate: &Candidate,
        row: Row,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let live = candidate.selectable() && !row.saved && !self.busy;
        let check = div()
            .id(("scan-select", index))
            .flex_none()
            .size(px(style::CONTROL))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(style::R_SM))
            .child(ui::check_box(row.selected).mt_0())
            .when(!candidate.selectable() || row.saved, |d| d.opacity(0.35));
        let check = if live {
            self.wire(
                Action::Select(index),
                ui::press(check.cursor_pointer().hover(|s| s.bg(style::hover())))
                    .focus_visible(|s| s.shadow(vec![ui::ring()])),
                format!("Add {}", candidate.variable),
                Some(row.selected),
                cx,
            )
        } else {
            check.into_any_element()
        };
        let title = if candidate.name.is_empty() {
            candidate
                .provider
                .map_or("Database URL", |provider| provider.name())
                .to_owned()
        } else {
            candidate.name.clone()
        };
        let detail = match (&candidate.note, candidate.endpoint.is_empty()) {
            (Some(note), true) => note.clone(),
            (Some(note), false) => format!("{}. {note}", candidate.endpoint),
            (None, _) => candidate.endpoint.clone(),
        };
        let mut trailing = div().flex_none().flex().items_center().gap(px(style::S3));
        if row.saved {
            trailing = trailing.child(ui::badge("Added").text_color(style::ok()));
        } else if let Some(badge) = status_badge(candidate.status).filter(|_| !row.selected) {
            trailing = trailing.child(ui::badge(badge));
        }
        if candidate.selectable() && !row.saved && row.selected {
            let environment = style::env_name(row.environment);
            let env = ui::tool_button(("scan-env", index), environment, None, live, false)
                .child(ui::env_dot(Some(row.environment)));
            let read_only = ui::tool_button(
                ("scan-read-only", index),
                if row.read_only {
                    "Read-only"
                } else {
                    "Read and write"
                },
                None,
                live,
                row.read_only,
            );
            if live {
                trailing = trailing
                    .child(self.wire(
                        Action::Environment(index),
                        env,
                        format!("{} environment, {environment}. Activate to change", title),
                        None,
                        cx,
                    ))
                    .child(self.wire(
                        Action::ReadOnly(index),
                        read_only,
                        format!("{title} read-only"),
                        Some(row.read_only),
                        cx,
                    ));
            } else {
                trailing = trailing.child(env).child(read_only);
            }
        }
        div()
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .gap(px(style::S4))
            .px(px(style::S4))
            .py(px(style::S3))
            .border_b_1()
            .border_color(style::line_soft())
            .when(!candidate.selectable() || row.saved, |d| {
                d.bg(style::panel())
            })
            .child(check)
            .child(ui::provider_mark(candidate.provider, candidate.engine))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(style::S1))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(style::S4))
                            .child(
                                div()
                                    .flex_none()
                                    .max_w_full()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_color(if candidate.selectable() {
                                        style::text()
                                    } else {
                                        style::dim()
                                    })
                                    .child(title),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .font_family(style::MONO)
                                    .text_size(px(style::FONT_SMALL))
                                    .text_color(style::dim())
                                    .child(format!("{} · {}", candidate.variable, candidate.file)),
                            ),
                    )
                    .when(!detail.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(style::FONT_SMALL))
                                .text_color(style::dim())
                                .child(detail),
                        )
                    }),
            )
            .child(trailing)
    }
}

impl Render for ProjectScan {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.rows.iter().filter(|row| row.selected).count();
        let folder = self.report.as_ref().map(|report| report.folder.clone());
        let header = div()
            .flex_none()
            .flex()
            .items_baseline()
            .gap(px(style::S5))
            .pb(px(style::S5))
            .child(
                div()
                    .flex_none()
                    .text_size(px(style::FONT_TITLE))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(style::text())
                    .child("Scan project folder"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(style::dim())
                    .child(match (&self.report, self.busy) {
                        (Some(report), _) => {
                            format!("{} · {}", report.folder, summary(report, &self.rows))
                        }
                        (None, true) => "Choose a folder…".into(),
                        (None, false) => String::new(),
                    }),
            );
        let list = div()
            .on_children_prepainted(self.navigation.start_scroll_region())
            .id("scan-candidates")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(style::R_MD))
            .border_1()
            .border_color(style::line())
            .track_scroll(&self.navigation.scroll)
            .overflow_y_scroll();
        let list = match &self.report {
            Some(report) if !report.candidates.is_empty() => list.children(
                report
                    .candidates
                    .iter()
                    .zip(self.rows.iter().copied())
                    .enumerate()
                    .map(|(index, (candidate, row))| self.candidate(index, candidate, row, cx)),
            ),
            Some(report) => list.child(ui::empty_state(
                "icons/folder.svg",
                summary(report, &self.rows),
                Some(
                    "dbunk reads .env files in the folder, its prisma folder and each package under apps and packages."
                        .into(),
                ),
                None,
            )),
            None => list,
        };
        let footer = div()
            .on_children_prepainted(self.navigation.end_scroll_region())
            .flex_none()
            .flex()
            .items_center()
            .gap(px(style::S4))
            .pt(px(style::S5))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(style::FONT_SMALL))
                    .text_color(style::dim())
                    .child(if self.busy && self.report.is_some() {
                        "Working…"
                    } else {
                        "Files are read once and never changed. Passwords are stored with your other credentials."
                    }),
            )
            .child(self.button(
                Action::Choose,
                if folder.is_some() {
                    "Choose another folder…"
                } else {
                    "Choose folder…"
                },
                ui::Variant::Secondary,
                !self.busy,
                cx,
            ))
            .child(self.button(
                Action::Cancel,
                if self.saved > 0 { "Done" } else { "Cancel" },
                ui::Variant::Ghost,
                !self.busy,
                cx,
            ))
            .child(self.button(
                Action::Add,
                &match selected {
                    0 => "Add connections".to_owned(),
                    1 => "Add 1 connection".to_owned(),
                    count => format!("Add {count} connections"),
                },
                ui::Variant::Primary,
                selected > 0 && !self.busy,
                cx,
            ));
        div()
            .id("project-scan")
            .role(Role::Dialog)
            .aria_label("Scan project folder")
            .track_focus(&self.focus)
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
                    .id("project-scan-titlebar")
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
                    .max_w(px(style::TOOL_COLUMN + 200.))
                    .mx_auto()
                    .px(px(style::S6))
                    .pb(px(style::S6))
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(list)
                    .when_some(self.error.clone(), |root, error| {
                        root.child(
                            div()
                                .pt(px(style::S4))
                                .child(ui::error_banner("project-scan-error", error)),
                        )
                    })
                    .child(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbunk_lib::backend::project_scan::scan_sources;

    fn report() -> Report {
        let neon = "ep-cool-darkness-123456.us-east-2.aws.neon.tech";
        scan_sources(
            "acme-web",
            &[
                (
                    ".env.local".into(),
                    format!(
                        "DATABASE_URL=postgres://u:p@ep-cool-darkness-123456-pooler.us-east-2.aws.neon.tech/neondb\n\
                         DATABASE_URL_UNPOOLED=postgres://u:p@{neon}/neondb\n\
                         INTERNAL=postgres://u:p@postgres.railway.internal/railway\n"
                    ),
                ),
                (
                    ".env.production".into(),
                    "DATABASE_URL=postgres://u:p@db.example/app\n".into(),
                ),
            ],
        )
    }

    #[test]
    fn only_ready_rows_start_selected_and_production_starts_read_only() {
        let report = report();
        let rows = initial_rows(&report);
        let state: Vec<_> = rows
            .iter()
            .map(|row| (row.selected, row.read_only))
            .collect();
        assert_eq!(
            state,
            [(false, false), (true, false), (false, false), (true, true)]
        );
        assert_eq!(
            summary(&report, &rows),
            "4 databases in 2 files · 2 selected"
        );
        assert_eq!(status_badge(report.candidates[0].status), Some("Duplicate"));
        assert_eq!(
            status_badge(report.candidates[2].status),
            Some("Private address")
        );
    }

    #[test]
    fn empty_scans_say_what_was_looked_at() {
        let none = scan_sources("x", &[]);
        assert_eq!(summary(&none, &[]), "No .env files in this folder");
        let quiet = scan_sources("x", &[(".env".into(), "PORT=3000\n".into())]);
        assert_eq!(summary(&quiet, &[]), "No database URLs in 1 file");
    }

    #[test]
    fn environments_cycle_and_failures_name_the_connection() {
        use DevelopmentEnvironment::*;
        let mut environment = Development;
        let mut seen = Vec::new();
        for _ in 0..4 {
            environment = next_environment(environment);
            seen.push(environment);
        }
        assert_eq!(seen, [Test, Staging, Production, Development]);
        assert_eq!(save_outcome(2, &[]), None);
        assert_eq!(
            save_outcome(
                1,
                &[
                    ("acme Neon".into(), "Keychain is locked".into()),
                    ("acme Upstash".into(), "x".into())
                ]
            )
            .as_deref(),
            Some("Added 1. acme Neon and 1 more could not be saved: Keychain is locked")
        );
    }
}
