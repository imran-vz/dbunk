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
    data: structure_diff::Selection,
    view_only: bool,
}

enum Reader {
    Session(Driver),
    Postgres(Backend, String),
}

impl Reader {
    async fn capture_all(
        &self,
        namespace: &str,
        names: &[String],
        cancel: &files::Cancellation,
    ) -> Result<structure_diff::Selection, String> {
        let mut data = structure_diff::Selection::new();
        if let Self::Postgres(backend, connection) = self {
            let id = uuid::Uuid::new_v4().to_string();
            let doc = backend
                .open_data_document("structure-export", &id, connection)
                .await
                .map_err(|_| "Could not open a PostgreSQL structure reader")?;
            let operation = async {
                for table in names {
                    if cancel.is_cancelled() {
                        return Err("Cancelled".to_owned());
                    }
                    let shape = backend
                        .table_structure(
                            &doc,
                            TableStructureRequest {
                                schema: namespace.into(),
                                table: table.clone(),
                                expected: None,
                            },
                        )
                        .await
                        .map_err(|_| {
                            format!("Could not read the structure of {namespace}.{table}")
                        })?;
                    data.push(Snapshot::postgres(namespace, table, &shape)?)?;
                }
                Ok(())
            }
            .await;
            backend
                .close_data_document(&doc)
                .await
                .map_err(|_| "Could not close the PostgreSQL structure reader")?;
            operation?;
        } else if let Self::Session(session) = self {
            for table in names {
                if cancel.is_cancelled() {
                    return Err("Cancelled".to_owned());
                }
                let shape = Self::capture(session, namespace, table)
                    .await
                    .map_err(|e| format!("{namespace}.{table}: {e}"))?;
                data.push(shape)?;
            }
        }
        Ok(data)
    }

    async fn capture(session: &Driver, namespace: &str, table: &str) -> Result<Snapshot, String> {
        let stale = "The session changed. Refresh the table first.";
        let id = uuid::Uuid::new_v4().to_string();
        match session {
            Driver::MySql(s, epoch) if s.data_epoch() == *epoch => {
                let data = s
                    .structure(namespace.into(), table.into())
                    .await
                    .map_err(|e| e.to_string())?;
                Snapshot::mysql(namespace, table, &data)
            }
            Driver::SQLite(s) => {
                let data = s
                    .structure(s.ticket(), namespace.into(), table.into())
                    .await
                    .map_err(|e| e.to_string())?;
                Snapshot::sqlite(namespace, table, &data)
            }
            Driver::Remote(s, epoch) if s.data_epoch() == Some(*epoch) => {
                let data = s.structure(namespace, table, &id).await?;
                if s.data_epoch() != Some(*epoch) {
                    return Err(stale.into());
                }
                Snapshot::tabular(s.engine_name(), namespace, table, &data)
            }
            Driver::ClickHouse(s, epoch) if s.data_epoch() == *epoch => {
                let data = s
                    .structure(namespace, table, &id)
                    .await
                    .map_err(|e| e.message)?;
                Snapshot::tabular("ClickHouse", namespace, table, &data)
            }
            _ => Err(stale.into()),
        }
    }
}

fn table_names(text: &str) -> Result<Vec<String>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let names =
        exchange::comparison_keys(text).map_err(|_| "Use a list of table names or a JSON array")?;
    let mut unique = std::collections::HashSet::new();
    if names.is_empty()
        || names.len() > 64
        || names.iter().any(|n| {
            n.trim().is_empty()
                || n.len() > 1024
                || n.chars().any(char::is_control)
                || !unique.insert(n)
        })
    {
        return Err("Enter 1 to 64 distinct table names in this namespace".into());
    }
    Ok(names)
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

    pub(super) fn read_structure(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        if self
            .exchange
            .tables
            .update(cx, |field, cx| field.composing(window, cx))
        {
            self.status = "Finish entering the table names".into();
            return;
        }
        let requested = self
            .exchange
            .tables
            .read(cx)
            .value(cx)
            .map_err(str::to_owned)
            .and_then(|s| table_names(&s));
        let names = match requested {
            Ok(names) if !names.is_empty() => names,
            Ok(_)
                if !matches!(action, Action::PinStructure)
                    && pin.as_ref().is_some_and(|p| p.data.len() > 1) =>
            {
                pin.as_ref()
                    .unwrap()
                    .data
                    .names()
                    .map(str::to_owned)
                    .collect()
            }
            Ok(_) => vec![table.clone()],
            Err(message) => {
                self.status = message;
                return;
            }
        };
        let count = names.len();
        let explicit_set = count > 1 || names[0] != table;
        let prior = pin.clone();
        let token = files::Cancellation::default();
        let runtime = self.host.runtime.clone();
        let job = self
            .host
            .files
            .start(&self.host.runtime, token.clone(), move |cancel| {
                if cancel.is_cancelled() {
                    return Err("Cancelled".into());
                }
                let data = runtime.block_on(reader.capture_all(&namespace, &names, cancel))?;
                if cancel.is_cancelled() {
                    return Err("Cancelled".into());
                }
                let label = if count == 1 {
                    format!("{namespace}.{}", names[0])
                } else {
                    let mut list = names.join(", ");
                    let end = list.floor_char_boundary(160);
                    if end < list.len() {
                        list.truncate(end);
                        list.push('…');
                    }
                    format!("{namespace} · {count} tables · {list}")
                };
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
                let diff = match (original.data.single(), data.single()) {
                    (Some(left), Some(right)) => structure_diff::compare(left, right)?,
                    _ => structure_diff::compare_selection(&original.data, &data)?,
                };
                let (file, content) = if matches!(action, Action::StructureDiff(true)) {
                    (
                        "migration.sql",
                        diff.migration.ok_or(
                            "No eligible column, index or constraint changes. Review the structure report.",
                        )?,
                    )
                } else {
                    ("structure.json", diff.report)
                };
                Ok(Output::Preview(Arc::new(exchange::Artifact {
                    file,
                    content,
                    source: Some(original.label.clone()),
                    summary: if matches!(action,Action::StructureDiff(true)) {
                        format!("Preview only · {} need manual review · Check names, locks and existing rows",diff.manual)
                    } else {
                        format!("{} additions · {} removals · {} changes · {} need manual review",diff.added, diff.removed, diff.changed, diff.manual)
                    },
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
        self.status = if explicit_set {
            format!("Reading {count} table structures…")
        } else {
            "Reading table structure…".into()
        };
        self.exchange.lock(true, cx);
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
                        let mut active=this.host.pinned_structure.lock().unwrap();
                        let unchanged=match (&prior,active.as_ref()){
                            (Some(before),Some(now))=>Arc::ptr_eq(before,now),
                            (None,None)=>true,
                            _=>false,
                        };
                        if !unchanged{
                            this.status="Another tab changed the pin. Pin these tables again to replace it.".into();
                            this.exchange.lock(false,cx);
                            cx.notify();
                            return;
                        }
                        *active=Some(pin.clone());
                        drop(active);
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
                this.exchange.lock(this.exchange.artifact.is_some(),cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::table_names;
    #[test]
    fn selection_preserves_quoted_identifiers_and_rejects_ambiguous_lists() {
        assert!(table_names(" ").unwrap().is_empty());
        assert_eq!(table_names("a, b").unwrap(), ["a", "b"]);
        assert_eq!(
            table_names(r#"["one,two"," b "]"#).unwrap(),
            ["one,two", " b "]
        );
        for invalid in ["[]", "a,,b", "a, a", "[1]"] {
            assert!(table_names(invalid).is_err());
        }
    }
}
