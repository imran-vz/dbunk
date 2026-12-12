//! Capture is explicit. The pin owns a detached encrypted copy, never a
//! database session. Comparing reads the current table only after the picker.
use super::*;
use dbunk_lib::backend::{
    Backend, dataset, grid_changes::TablePin, table_export::TableExportRequest,
};
use std::sync::Mutex;

pub(crate) struct PinnedTable {
    pub(crate) label: String,
    pub(crate) snapshot: Arc<TablePin>,
}

enum Reader {
    Session(Whole),
    Postgres(Backend, String, TableExportRequest),
}
impl Reader {
    fn capture(
        self,
        runtime: &tokio::runtime::Handle,
        cancel: &files::Cancellation,
    ) -> Result<TablePin, String> {
        match self {
            Self::Session(whole) => TablePin::capture(runtime, cancel, |sink| whole.read(sink)),
            Self::Postgres(backend, connection, request) => {
                let id = uuid::Uuid::new_v4().to_string();
                let doc = runtime
                    .block_on(backend.open_data_document("table-comparison", &id, &connection))
                    .map_err(|_| "Could not open a PostgreSQL table reader")?;
                let result = TablePin::capture(runtime, cancel, |sink| async {
                    backend
                        .stream_table_export(&doc, request, sink)
                        .await
                        .map_err(|e| match e {
                            dbunk_lib::backend::data::DataError::Catalog(reason) => {
                                reason.to_string()
                            }
                            _ => "PostgreSQL table reader is no longer available".into(),
                        })
                });
                runtime
                    .block_on(backend.close_data_document(&doc))
                    .map_err(|_| "Could not close the PostgreSQL table reader")?;
                result
            }
        }
    }
}

enum Completed {
    Pinned(Mutex<Option<Arc<TablePin>>>),
    Report(dataset::FileComparison),
}
impl ExportView {
    pub(super) fn table_operation(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((schema, table)) = self.capture.target.clone() else {
            return;
        };
        let compare = matches!(action, Action::CompareTables);
        let select = matches!(action, Action::PinSubset);
        let subset = self.exchange.subset;
        let mut label = format!("{schema}.{table}");
        let reader = match (&self.whole, &self.pg_connection) {
            (Some(whole), _) => Reader::Session(whole.clone()),
            (_, Some(id)) => Reader::Postgres(
                self.host.backend.clone(),
                id.clone(),
                TableExportRequest {
                    schema,
                    table,
                    expected: None,
                },
            ),
            _ => return,
        };
        let original = self.host.pinned_table.lock().unwrap().clone();
        let report = if compare || select {
            let Some(source) = original.clone() else {
                self.status = "Pin a whole table first".into();
                return;
            };
            let field = &self.exchange.keys;
            if field.update(cx, |f, cx| f.composing(window, cx)) {
                self.status = "Finish entering the key columns".into();
                return;
            }
            let keys = field
                .read(cx)
                .value(cx)
                .map_err(str::to_owned)
                .and_then(|text| exchange::comparison_keys(&text));
            let keys = match keys {
                Ok(keys) if !keys.is_empty() && keys.iter().all(|v| !v.trim().is_empty()) => keys,
                _ => {
                    self.status = "Enter the unique row keys for both tables".into();
                    return;
                }
            };
            if select {
                label = format!(
                    "{} · {} vs {label}",
                    self.exchange.subset_label(),
                    source.label
                );
                label.truncate(label.floor_char_boundary(1024));
            }
            let picker = compare
                .then(|| cx.prompt_for_new_path(std::path::Path::new("/tmp"), Some("tables.json")));
            Some((source, keys, picker))
        } else {
            None
        };
        let token = files::Cancellation::default();
        self.cancellation = Some(token.clone());
        self.busy = true;
        self.exchange.lock(true, cx);
        self.status = if compare {
            "Choose a new JSON report. The current table will be read in full."
        } else {
            "Reading the whole table into a temporary encrypted copy…"
        }
        .into();
        let host = self.host.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result: Result<_, String> = async {
                let compare = if let Some((pin, keys, picker)) = report {
                    let path = if let Some(picker) = picker {
                        let Some(path) = picker
                            .await
                            .map_err(|_| "Picker closed")?
                            .map_err(|_| "Could not choose the report path")?
                        else {
                            return Ok(None);
                        };
                        Some(path)
                    } else {
                        None
                    };
                    Some((pin, keys, path))
                } else {
                    None
                };
                if token.is_cancelled() {
                    return Ok(None);
                }
                let runtime = host.runtime.clone();
                let job = host
                    .files
                    .start(&host.runtime, token.clone(), move |cancel| {
                        let data = reader.capture(&runtime, cancel)?;
                        let snapshot = match compare {
                            Some((pin, keys, Some(path))) => {
                                return Ok(Completed::Report(dataset::compare_tables(
                                    &pin.snapshot,
                                    &data,
                                    &keys,
                                    &path,
                                    cancel,
                                )?));
                            }
                            Some((pin, keys, None)) => dataset::select_rows(
                                &runtime,
                                &pin.snapshot,
                                &data,
                                &keys,
                                subset,
                                cancel,
                            )?,
                            None => data,
                        };
                        Ok(Completed::Pinned(Mutex::new(Some(Arc::new(snapshot)))))
                    })?;
                job.finish().await.map(Some)
            }
            .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.cancellation = None;
                this.exchange.lock(false, cx);
                this.status = match result {
                    Err(e) => e,
                    Ok(None) => "Table read cancelled".into(),
                    Ok(Some(done)) => match &*done {
                        Completed::Report(r) => format!(
                            "Report saved · {} added · {} missing · {} changed · {} unchanged",
                            r.added, r.missing, r.changed, r.unchanged
                        ),
                        Completed::Pinned(slot) => {
                            let mut active = host.pinned_table.lock().unwrap();
                            let same = match (&*active, &original) {
                                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                                (None, None) => true,
                                _ => false,
                            };
                            let snapshot = slot.lock().unwrap().take();
                            if !same {
                                "Another tab changed the pinned table. Pin again to replace it."
                                    .into()
                            } else if token.is_cancelled() {
                                "Table read cancelled".into()
                            } else if select && snapshot.as_ref().is_some_and(|pin| pin.rows() == 0)
                            {
                                "No rows matched. The original pin is unchanged.".into()
                            } else if let Some(snapshot) = snapshot {
                                let message = format!("Pinned {label} · {} rows", snapshot.rows());
                                *active = Some(Arc::new(PinnedTable { label, snapshot }));
                                message
                            } else {
                                "The snapshot is no longer available".into()
                            }
                        }
                    },
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl PinnedTable {
    pub(crate) fn changed_rows(host: &Host) -> Option<Arc<Self>> {
        host.pinned_table
            .lock()
            .unwrap()
            .clone()
            .filter(|pin| pin.snapshot.comparison_keys().is_some())
    }

    pub(crate) async fn match_rows(
        self: &Arc<Self>,
        host: &Host,
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        token: files::Cancellation,
    ) -> Result<Vec<dbunk_lib::backend::grid_changes::Replacements>, String> {
        let snapshot = self.snapshot.clone();
        let job = host
            .files
            .start(&host.runtime, token.clone(), move |cancel| {
                snapshot
                    .matched_updates(&columns, &rows, cancel)
                    .map(|rows| Mutex::new(Some(rows)))
            })?;
        let result = job.finish().await?;
        if token.is_cancelled()
            || !Self::changed_rows(host).is_some_and(|pin| Arc::ptr_eq(self, &pin))
        {
            return Err("Pinned changes are no longer available. Review the current pin.".into());
        }
        result
            .lock()
            .map_err(|_| "Comparison interrupted")?
            .take()
            .ok_or_else(|| "Comparison interrupted".into())
    }
}
