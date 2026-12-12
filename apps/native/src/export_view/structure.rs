//! A pin owns metadata, never a live session. Only an explicit button press
//! reads a catalog. The generated migration is a file preview, never executed.
use super::*;
use crate::{grid_changes_view::Driver, ui};
use dbunk_lib::backend::{
    Backend,
    structure_diff::{self, Snapshot},
    table_structure::TableStructureRequest,
};

pub(crate) struct PinnedStructure {
    pub(super) label: String,
    data: Snapshot,
    view_only: bool,
}

enum Reader {
    Session(Driver),
    Postgres(Backend, String),
}

impl Reader {
    async fn capture(&self, namespace: &str, table: &str) -> Result<Snapshot, String> {
        let stale = "The session changed. Refresh the table first.";
        let id = uuid::Uuid::new_v4().to_string();
        match self {
            Self::Session(Driver::MySql(s, epoch)) if s.data_epoch() == *epoch => {
                let data = s
                    .structure(namespace.into(), table.into())
                    .await
                    .map_err(|e| e.to_string())?;
                Snapshot::mysql(namespace, table, &data)
            }
            Self::Session(Driver::SQLite(s)) => {
                let data = s
                    .structure(s.ticket(), namespace.into(), table.into())
                    .await
                    .map_err(|e| e.to_string())?;
                Snapshot::sqlite(namespace, table, &data)
            }
            Self::Session(Driver::Remote(s, epoch)) if s.data_epoch() == Some(*epoch) => {
                let data = s.structure(namespace, table, &id).await?;
                if s.data_epoch() != Some(*epoch) {
                    return Err(stale.into());
                }
                Snapshot::tabular(s.engine_name(), namespace, table, &data)
            }
            Self::Session(Driver::ClickHouse(s, epoch)) if s.data_epoch() == *epoch => {
                let data = s
                    .structure(namespace, table, &id)
                    .await
                    .map_err(|e| e.message)?;
                Snapshot::tabular("ClickHouse", namespace, table, &data)
            }
            Self::Postgres(backend, connection) => {
                let doc = backend
                    .open_data_document("structure-export", &id, connection)
                    .await
                    .map_err(|_| "Could not open a PostgreSQL structure reader")?;
                let result = backend
                    .table_structure(
                        &doc,
                        TableStructureRequest {
                            schema: namespace.into(),
                            table: table.into(),
                            expected: None,
                        },
                    )
                    .await;
                backend
                    .close_data_document(&doc)
                    .await
                    .map_err(|_| "Could not close the PostgreSQL structure reader")?;
                Snapshot::postgres(
                    namespace,
                    table,
                    &result.map_err(|_| "Could not read PostgreSQL table structure")?,
                )
            }
            _ => Err(stale.into()),
        }
    }
}

enum Output {
    Pin(Arc<PinnedStructure>),
    Preview(Arc<exchange::Artifact>),
}

impl ExportView {
    pub(super) fn can_read_structure(&self) -> bool {
        self.capture.target.is_some() && (self.whole.is_some() || self.pg_connection.is_some())
    }

    pub(super) fn structure_controls(&self, cx: &Context<Self>) -> gpui::Div {
        ui::toolbar()
            .child(self.button(18, "Pin structure".into(), Action::PinStructure, cx))
            .child(self.button(
                19,
                "Compare structure".into(),
                Action::StructureDiff(false),
                cx,
            ))
            .child(self.button(
                20,
                "Preview migration".into(),
                Action::StructureDiff(true),
                cx,
            ))
            .child(self.button(21, "Clear structure".into(), Action::ClearStructure, cx))
    }

    pub(super) fn read_structure(&mut self, action: Action, cx: &mut Context<Self>) {
        let Some((namespace, table)) = self.capture.target.clone() else {
            return;
        };
        let reader = match (&self.whole, &self.pg_connection) {
            (Some(whole), _) => Reader::Session(whole.session.clone()),
            (_, Some(id)) => Reader::Postgres(self.host.backend.clone(), id.clone()),
            _ => return,
        };
        let view_only = self.view_only;
        let pin = self.host.pinned_structure.lock().unwrap().clone();
        let token = files::Cancellation::default();
        let runtime = self.host.runtime.clone();
        let job = self
            .host
            .files
            .start(&self.host.runtime, token.clone(), move |cancel| {
                if cancel.is_cancelled() {
                    return Err("Cancelled".into());
                }
                let data = runtime.block_on(reader.capture(&namespace, &table))?;
                if cancel.is_cancelled() {
                    return Err("Cancelled".into());
                }
                let label = format!("{namespace}.{table}");
                if matches!(action, Action::PinStructure) {
                    return Ok(Output::Pin(Arc::new(PinnedStructure {
                        label,
                        data,
                        view_only,
                    })));
                }
                let original = pin.ok_or("Pin a source structure first")?;
                if matches!(action, Action::StructureDiff(true))
                    && (view_only || original.view_only)
                {
                    return Err("Migration previews require two base tables".into());
                }
                let diff = structure_diff::compare(&original.data, &data)?;
                let (file, content) = if matches!(action, Action::StructureDiff(true)) {
                    (
                        "migration.sql",
                        diff.migration.ok_or(
                            "No automatic ADD COLUMN suggestions. Review the structure report.",
                        )?,
                    )
                } else {
                    ("structure.json", diff.report)
                };
                Ok(Output::Preview(Arc::new(exchange::Artifact {
                    file,
                    content,
                    source: Some(original.label.clone()),
                    summary: format!(
                        "{} additions · {} removals · {} changes · {} need manual review",
                        diff.added, diff.removed, diff.changed, diff.manual
                    ),
                })))
            });
        let job = match job {
            Ok(job) => job,
            Err(e) => {
                self.status = e.into();
                return;
            }
        };
        self.busy = true;
        self.cancellation = Some(token.clone());
        self.status = "Reading table structure…".into();
        self.exchange.artifact = None;
        let lease = self.capture.lease.clone();
        cx.spawn(async move |this, cx| {
            let result = job.finish().await;
            drop(lease);
            this.update(cx, |this, cx| {
                this.busy = false;
                this.cancellation = None;
                match result.as_deref() {
                    _ if token.is_cancelled() => this.status = "Structure read cancelled".into(),
                    Ok(Output::Pin(pin)) => {
                        *this.host.pinned_structure.lock().unwrap() = Some(pin.clone());
                        this.status = format!(
                            "Pinned {}. Open Structure in the destination export panel.",
                            pin.label
                        );
                    }
                    Ok(Output::Preview(artifact)) => {
                        this.status = artifact.summary.clone();
                        this.exchange.artifact = Some(artifact.clone());
                    }
                    Err(e) => this.status = e.clone(),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
