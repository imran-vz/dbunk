//! The designer has no driver. It can only request a fresh editor on the
//! connection that owned the form when it opened.
use super::*;
use crate::forms::create_table::{Designer, Event, Target};
use dbunk_lib::backend::{DevelopmentEngineConnection as Connection, structure_diff::Dialect};

impl Workspace {
    pub(super) fn can_create_table(&self) -> bool {
        self.current_connection().is_some_and(|connection| {
            connection.unsupported_reason.is_none()
                && !matches!(connection.settings, None | Some(Connection::Redis(_)))
        })
    }

    fn design_target(&self, cx: &gpui::App) -> Option<Target> {
        let connection = self.current_connection()?;
        if connection.unsupported_reason.is_some() {
            return None;
        }
        let (dialect, default, read_only) = match connection.settings.as_ref()? {
            Connection::PostgreSQL(pg) => (Dialect::Postgres, "public", pg.read_only),
            Connection::SQLite(db) => (Dialect::Sqlite, "main", db.read_only),
            Connection::MySQL(db) => (Dialect::Mysql, db.database.as_str(), db.read_only),
            Connection::ClickHouse(db) => (
                Dialect::ClickHouse,
                if db.database.is_empty() {
                    "default"
                } else {
                    db.database.as_str()
                },
                db.read_only,
            ),
            Connection::SqlServer(db) => (Dialect::SqlServer, "dbo", db.read_only),
            Connection::Cassandra(db) => (Dialect::Cassandra, db.database.as_str(), db.read_only),
            Connection::Redis(_) => return None,
        };
        let active = if dialect == Dialect::Postgres {
            self.active_index().and_then(|i| {
                let document = &self.documents[i].metadata;
                (document.connection_id.as_ref() == Some(&connection.id))
                    .then(|| document.table.as_ref().map(|t| t.schema.clone()))
                    .flatten()
            })
        } else {
            self.active_engine()?.draft_namespace(cx)
        };
        Some(Target {
            id: connection.id.clone(),
            name: connection.name.clone(),
            engine: connection.engine.clone(),
            environment: connection.environment,
            read_only,
            dialect,
            namespace: active
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.to_owned()),
        })
    }

    /// Opens the project folder scan. Saved connections join the project
    /// the sidebar currently shows.
    pub(super) fn scan_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::forms::project_scan::{Event, ProjectScan};
        if !self.general_profile() {
            return self.refuse("Project scanning is unavailable in this profile", cx);
        }
        let project = self.shell.project.clone().unwrap_or_default();
        let view = ProjectScan::open(self.host.clone(), project, window, cx);
        self._dialog_events = Some(
            cx.subscribe_in(&view, window, |this, _, event, window, cx| {
                this.dialog = None;
                this._dialog_events = None;
                match event {
                    Event::Saved => this.settle_form_change(window, cx),
                    Event::Cancel => {}
                }
                if let Some(focus) = this.previous_focus.take() {
                    window.focus(&focus, cx)
                } else {
                    this.focus_active(window, cx)
                }
                cx.notify();
            }),
        );
        view.update(cx, |view, cx| view.focus(window, cx));
        self.dialog = Some(view.into());
        cx.notify();
    }

    pub(super) fn create_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.design_target(cx) else {
            self.refuse("Select a table connection first", cx);
            return;
        };
        let full = self
            .active_engine()
            .map_or(self.documents.len() >= 16, |engine| {
                engine.tabs(cx).len() >= 16
            });
        if full {
            self.refuse("Close a tab before creating a table", cx);
            return;
        }
        let form = match Designer::open(target.clone(), &self.retained, window, cx) {
            Ok(form) => form,
            Err(reason) => return self.refuse(reason, cx),
        };
        self._dialog_events = Some(cx.subscribe_in(
            &form,
            window,
            move |this, form, event, window, cx| {
                if let Event::Open { namespace, sql } = event {
                    if this.busy
                        || this.closing
                        || this.loading
                        || this.cleanup_failed
                        || this.design_target(cx).as_ref() != Some(&target)
                    {
                        form.update(cx, |view, cx| {
                            view.refuse(
                                "The destination changed or is unavailable. Check the connection.",
                                cx,
                            )
                        });
                        return;
                    }
                    let opened = if target.dialect == Dialect::Postgres {
                        let count = this.documents.len();
                        this.open_library_query(
                            &crate::query_library_view::OpenQuery {
                                connection: Some(target.id.clone()),
                                name: "Create table".into(),
                                sql: sql.clone(),
                                saved_id: None,
                            },
                            window,
                            cx,
                        );
                        this.documents.len() > count
                    } else {
                        this.active_engine().cloned().is_some_and(|surface| {
                            surface.open_ddl(namespace.clone(), sql.clone(), window, cx)
                        })
                    };
                    if !opened {
                        form.update(cx, |view, cx| {
                            view.refuse("No query tab available. Close a tab and try again.", cx)
                        });
                        return;
                    }
                }
                this.dialog = None;
                this._dialog_events = None;
                if matches!(event, Event::Cancel) {
                    if let Some(focus) = this.previous_focus.take() {
                        window.focus(&focus, cx)
                    } else {
                        this.focus_active(window, cx)
                    }
                }
                cx.notify();
            },
        ));
        form.update(cx, |view, cx| view.focus(window, cx));
        self.dialog = Some(form.into());
        cx.notify();
    }
}
