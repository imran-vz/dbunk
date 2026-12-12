//! Result and structure pins retain separate, bounded, immutable snapshots.
use super::*;
use crate::{bounded_field::Field, style, ui};
use dbunk_lib::backend::dataset::{self, Dataset, TableSubset};
use gpui::px;

const ENGINES: [&str; 6] = [
    "PostgreSQL",
    "SQLite",
    "MySQL",
    "SQL Server",
    "Cassandra",
    "ClickHouse",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    File,
    Whole,
    Structure,
    Compare,
    Insert,
}

pub(crate) struct Pinned {
    pub(crate) data: Arc<Dataset>,
    label: String,
}

pub(super) struct Artifact {
    pub(super) file: &'static str,
    pub(super) content: String,
    pub(super) summary: String,
    pub(super) source: Option<String>,
}

pub(super) struct Exchange {
    pub(super) mode: Mode,
    pub(super) artifact: Option<Arc<Artifact>>,
    engine: usize,
    pub(super) keys: Entity<Field>,
    pub(super) subset: TableSubset,
    pub(super) tables: Entity<Field>,
    namespace: Entity<Field>,
    table: Entity<Field>,
}

pub(super) fn comparison_keys(value: &str) -> Result<Vec<String>, String> {
    if value.trim_start().starts_with('[') {
        serde_json::from_str(value).map_err(|_| "Enter a JSON array of key column names".into())
    } else {
        Ok(value
            .split(',')
            .map(|name| name.trim().to_owned())
            .collect())
    }
}

/// Compare only the projection that the user captured. Missing type metadata
/// must never be reported as an actual database type change.
fn compare_columns(
    before: &Dataset,
    after: &Dataset,
) -> Result<(dataset::Comparison, bool), String> {
    let typed = [before, after].iter().all(|data| {
        data.columns.len() == data.types.len() && data.types.iter().all(|ty| !ty.is_empty())
    });
    let layout = |data: &Dataset| {
        let mut columns = vec!["column".into(), "position".into()];
        if typed {
            columns.push("type".into());
        }
        let rows = data
            .columns
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let mut row = vec![Some(name.clone()), Some((i + 1).to_string())];
                if typed {
                    row.push(Some(data.types[i].clone()));
                }
                row
            })
            .collect();
        Dataset {
            columns,
            rows,
            types: Vec::new(),
            truncated: data.truncated,
        }
    };
    let report = dataset::compare(&layout(before), &layout(after), &["column".into()])?;
    Ok((report, typed))
}

impl Pinned {
    fn description(&self) -> String {
        format!("{} · {} rows", self.label, self.data.rows.len())
    }
}

impl Exchange {
    pub(super) fn new(
        capture: &Capture,
        window: &mut Window,
        cx: &mut Context<ExportView>,
    ) -> Self {
        let (namespace, table) = capture.target.clone().unwrap_or_default();
        let mut field =
            |name, value| cx.new(|cx| Field::new(name, FIELD_BYTES, false, value, window, cx));
        Self {
            mode: Mode::File,
            artifact: None,
            engine: 0,
            keys: field("Comparison key columns", String::new()),
            subset: TableSubset::SourceOnly,
            tables: field("Table names in the current namespace", String::new()),
            namespace: field("Destination schema or keyspace", namespace),
            table: field("Destination table", table),
        }
    }

    pub(super) fn next_subset(&mut self) {
        use TableSubset::*;
        self.subset = match self.subset {
            SourceOnly => ChangedSource,
            ChangedSource => NewOrChanged,
            NewOrChanged => CurrentOnly,
            CurrentOnly => ChangedCurrent,
            ChangedCurrent => Unchanged,
            Unchanged => SourceOnly,
        };
    }

    pub(super) fn subset_label(&self) -> &'static str {
        use TableSubset::*;
        match self.subset {
            SourceOnly => "Source only",
            ChangedSource => "Changed · source values",
            NewOrChanged => "New or changed · source values",
            CurrentOnly => "Current only",
            ChangedCurrent => "Changed · current values",
            Unchanged => "Unchanged",
        }
    }

    pub(super) fn script_target(
        &self,
        cx: &Context<ExportView>,
    ) -> Result<(&'static str, String, String), String> {
        let namespace = self.namespace.read(cx).value(cx)?;
        let table = self.table.read(cx).value(cx)?;
        if table.trim().is_empty() {
            return Err("Enter a destination table".into());
        }
        Ok((ENGINES[self.engine], namespace, table))
    }

    pub(super) fn fields(&self) -> Vec<&Entity<Field>> {
        match self.mode {
            Mode::File | Mode::Whole => vec![],
            Mode::Structure => vec![&self.tables],
            Mode::Compare => vec![&self.keys],
            Mode::Insert => vec![&self.namespace, &self.table],
        }
    }
    pub(super) fn lock(&self, readonly: bool, cx: &mut Context<ExportView>) {
        for field in self.fields() {
            field.update(cx, |f, cx| f.set_readonly(readonly, cx));
        }
    }
}

impl ExportView {
    pub(super) fn exchange_action(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.exchange.artifact = None;
        self.exchange.lock(false, cx);
        match action {
            Action::Panel(mode) => self.exchange.mode = mode,
            Action::Engine => self.exchange.engine = (self.exchange.engine + 1) % ENGINES.len(),
            Action::Pin => {
                let data = self.capture.data.clone();
                let label = self.capture.target.as_ref().map_or_else(
                    || "Query result".into(),
                    |(schema, name)| format!("{schema}.{name}"),
                );
                *self.host.pinned_result.lock().unwrap() = Some(Pinned { data, label });
                self.status = "Pinned this result. Open Export on another grid to compare.".into();
                return;
            }
            Action::ClearPin => {
                self.host.pinned_result.lock().unwrap().take();
            }
            Action::Preview => {
                if let Err(e) = self.preview_exchange(window, cx) {
                    self.status = e;
                }
                return;
            }
            _ => return,
        }
        if self.exchange.mode == Mode::Structure {
            self.status = "Pin a source structure, then compare it with a destination table".into();
            return;
        }
        if self.exchange.mode == Mode::Whole {
            self.status = "A new read starts when you choose a file".into();
            return;
        }
        self.status = format!(
            "{} rows captured from this grid",
            self.capture.data.rows.len()
        );
    }

    fn preview_exchange(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        for field in self.exchange.fields() {
            if field.update(cx, |field, cx| field.composing(window, cx)) {
                return Err("Finish entering the field before previewing".into());
            }
        }
        let value = |field: &Entity<Field>| field.read(cx).value(cx).map_err(str::to_owned);
        let data = self.capture.data.clone();
        let operation: Box<dyn FnOnce() -> Result<Artifact, String> + Send> = match self
            .exchange
            .mode
        {
            Mode::Compare => {
                let (before, source) = self
                    .host
                    .pinned_result
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|pin| (pin.data.clone(), pin.description()))
                    .ok_or("Pin a source result first")?;
                let input = value(&self.exchange.keys)?;
                Box::new(move || {
                    let (report, scope, file) = if input.trim().is_empty() {
                        let (report, typed) = compare_columns(&before, &data)?;
                        let label = if typed {
                            "Column names, positions and types"
                        } else {
                            "Column names and positions only"
                        };
                        (report, label, "columns.json")
                    } else {
                        let keys = comparison_keys(&input)?;
                        (
                            dataset::compare(&before, &data, &keys)?,
                            "Rows",
                            "comparison.json",
                        )
                    };
                    Ok(Artifact {
                        file,
                        source: Some(source),
                        summary: format!(
                            "{scope} · {} added · {} missing · {} changed · {} unchanged",
                            report.added, report.missing, report.changed, report.unchanged
                        ),
                        content: report.report,
                    })
                })
            }
            Mode::Insert => {
                let (engine, namespace, table) = self.exchange.script_target(cx)?;
                Box::new(move || {
                    let content = dataset::insert_script(&data, engine, &namespace, &table)?;
                    Ok(Artifact {
                        file: "insert.sql",
                        source: None,
                        summary: format!(
                            "{} {engine} statements · Review destination types and keys before running",
                            data.rows.len()
                        ),
                        content,
                    })
                })
            }
            Mode::File | Mode::Whole | Mode::Structure => {
                return Err("Choose Compare or Insert script".into());
            }
        };
        let token = files::Cancellation::default();
        let job = self
            .host
            .files
            .start(&self.host.runtime, token.clone(), move |_| operation())?;
        self.cancellation = Some(token.clone());
        self.busy = true;
        self.exchange.lock(true, cx);
        self.status = "Preparing preview…".into();
        let lease = self.capture.lease.clone();
        cx.spawn(async move |this, cx| {
            let result = job.finish().await;
            drop(lease);
            this.update(cx, |this, cx| {
                this.cancellation = None;
                this.busy = false;
                match result {
                    _ if token.is_cancelled() => this.status = "Preview cancelled".into(),
                    Ok(artifact) => {
                        this.status = artifact.summary.clone();
                        this.exchange.artifact = Some(artifact);
                    }
                    Err(error) => this.status = error,
                }
                this.exchange.lock(this.exchange.artifact.is_some(), cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        Ok(())
    }

    pub(super) fn exchange_bar(&self, cx: &Context<Self>) -> gpui::Div {
        let mut bar = ui::toolbar();
        for (i, (mode, label)) in [
            (Mode::File, "File"),
            (Mode::Compare, "Compare"),
            (Mode::Insert, "Insert script"),
        ]
        .into_iter()
        .enumerate()
        {
            bar = bar.child(self.button(i + 6, label.into(), Action::Panel(mode), cx));
        }
        if self.can_read_structure() {
            bar =
                bar.child(self.button(17, "Structure".into(), Action::Panel(Mode::Structure), cx));
        }
        if self.whole.is_some() {
            bar = bar.child(self.button(14, "Whole table".into(), Action::Panel(Mode::Whole), cx));
        }
        bar = bar
            .child(ui::grow())
            .child(self.button(9, "Pin these rows".into(), Action::Pin, cx))
            .child(self.button(10, "Clear pin".into(), Action::ClearPin, cx));
        if self.exchange.mode != Mode::File {
            bar = bar.child(self.button(5, "Results".into(), Action::Close, cx));
        }
        bar
    }

    pub(super) fn exchange_body(&self, cx: &Context<Self>) -> gpui::Div {
        let x = &self.exchange;
        let field = |label: &'static str, input: &Entity<Field>| {
            div()
                .flex()
                .items_center()
                .gap(px(style::S3))
                .child(div().w(px(130.)).child(label))
                .child(ui::field().flex_1().min_w_0().child(input.clone()))
        };
        let mut body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .p(px(style::S4))
            .gap(px(style::S3));
        if x.mode == Mode::Structure {
            let pin = x
                .artifact
                .as_ref()
                .and_then(|a| a.source.clone())
                .or_else(|| {
                    self.host
                        .pinned_structure
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|p| p.label.clone())
                })
                .unwrap_or_else(|| "No structure pinned".into());
            let target = self
                .capture
                .target
                .as_ref()
                .map(|(s, t)| format!("{s}.{t}"))
                .unwrap_or_default();
            body = body
                .child(format!("Source · {pin}"))
                .child(format!("Current table · {target}"))
                .child(field("Table names",&x.tables))
                .child("List tables from this namespace, separated by commas. Blank uses the current table or matches a multi-table pin by name.")
                .child("Review suggested additions and handle other changes manually.");
        } else if x.mode == Mode::Compare {
            // A different tab may have replaced the pin since this report ran.
            let source = x
                .artifact
                .as_ref()
                .and_then(|report| report.source.clone())
                .or_else(|| {
                    self.host
                        .pinned_result
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(Pinned::description)
                })
                .unwrap_or_else(|| "None. File comparison works without a pin.".into());
            body = body
                .child(format!("Pinned source · {source}"))
                .child(field("Row keys", &x.keys))
                .child("Separate keys with commas. Leave blank to compare grid columns.");
            if self.can_read_structure() {
                let label = self
                    .host
                    .pinned_table
                    .lock()
                    .unwrap()
                    .as_ref()
                    .map(|p| format!("{} · {} rows", p.label, p.snapshot.rows()))
                    .unwrap_or_else(|| "None".into());
                body=body.child(format!("Pinned whole table · {label}")).child("Pin rows compares the whole table by key and replaces the encrypted pin with matching rows. Save pinned CSV uses the snapshot without another database read.");
            }
        } else {
            body = body
                .child(self.button(
                    11,
                    format!("Destination · {}", ENGINES[x.engine]),
                    Action::Engine,
                    cx,
                ))
                .child(field("Schema or keyspace", &x.namespace))
                .child(field("Table", &x.table))
                .child("Files must match grid headers in order. Scripts include duplicate rows. Review before running.");
            if ENGINES[x.engine] == "Cassandra" {
                body = body.child(div().text_color(style::warn()).child(
                    "Cassandra INSERT can overwrite existing rows. NULL can remove values.",
                ));
            }
        }
        if x.mode != Mode::Structure && self.capture.data.truncated {
            body = body.child(
                div()
                    .text_color(style::warn())
                    .child("Partial grid. Choose complete files or run a smaller query."),
            );
        }
        let mut bar = ui::toolbar();
        if self.busy {
            bar = bar.child(self.button(4, "Cancel".into(), Action::Cancel, cx));
        } else if let Some(artifact) = &x.artifact {
            let end = artifact.content.floor_char_boundary(64 * 1024);
            body = body.child(
                div()
                    .id("dataset-preview")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .font_family(style::MONO)
                    .text_size(px(style::FONT_DATA))
                    .child(artifact.content[..end].to_owned()),
            );
            if end < artifact.content.len() {
                body = body
                    .child("Preview limited to 64 KiB. The saved file includes the full output.");
            }
            bar = bar
                .child(self.button(13, "Edit options".into(), Action::Reset, cx))
                .child(
                    self.button(
                        3,
                        if artifact.file.ends_with(".json") {
                            "Save report"
                        } else {
                            "Save script"
                        }
                        .into(),
                        Action::Save,
                        cx,
                    ),
                );
        } else if x.mode == Mode::Structure {
            bar = self.structure_controls(cx);
        } else {
            bar = bar.child(
                self.button(
                    12,
                    if x.mode == Mode::Compare {
                        "Compare"
                    } else {
                        "Preview script"
                    }
                    .into(),
                    Action::Preview,
                    cx,
                ),
            );
        }
        if x.mode == Mode::Compare && x.artifact.is_none() && !self.busy {
            bar = bar
                .child(self.button(15, "Compare files…".into(), Action::CompareFiles(false), cx))
                .child(self.button(
                    16,
                    "Compare TSV files…".into(),
                    Action::CompareFiles(true),
                    cx,
                ));
        }
        if x.mode == Mode::Compare
            && self.can_read_structure()
            && x.artifact.is_none()
            && !self.busy
        {
            bar = bar
                .child(self.button(24, "Pin whole table".into(), Action::PinTable, cx))
                .child(self.button(
                    25,
                    "Compare whole tables…".into(),
                    Action::CompareTables,
                    cx,
                ))
                .child(self.button(
                    28,
                    format!("Rows: {}", x.subset_label()),
                    Action::CycleSubset,
                    cx,
                ))
                .child(self.button(27, "Pin rows".into(), Action::PinSubset, cx))
                .child(self.button(29, "Save pinned CSV".into(), Action::SavePin, cx))
                .child(self.button(26, "Clear table pin".into(), Action::ClearTable, cx));
        }
        if x.mode == Mode::Insert && x.artifact.is_none() && !self.busy {
            bar = bar
                .child(self.button(22, "File to script…".into(), Action::ScriptFile(false), cx))
                .child(self.button(23, "TSV to script…".into(), Action::ScriptFile(true), cx));
        }
        if matches!(x.mode, Mode::Compare | Mode::Insert) && x.artifact.is_none() {
            body = body.child(div().child(
                "CSV, TSV, JSON, JSON Lines, XML, Parquet, split ZIP or single-sheet XLSX. Use the TSV action for tab-separated text.",
            ));
        }
        body.child(bar)
    }
}

#[cfg(test)]
mod tests {
    use super::{Dataset, compare_columns, comparison_keys};
    #[test]
    fn empty_results_still_compare_layout_without_guessing_missing_types() {
        let before = Dataset {
            columns: vec!["id".into(), "tag".into()],
            types: vec!["int".into(), "text".into()],
            ..Default::default()
        };
        let mut after = Dataset {
            columns: vec!["id".into(), "other".into()],
            types: vec!["bigint".into(), "text".into()],
            ..Default::default()
        };
        let (report, typed) = compare_columns(&before, &after).unwrap();
        assert!(typed);
        assert_eq!((report.added, report.missing, report.changed), (1, 1, 1));
        after.types.clear();
        let (report, typed) = compare_columns(&before, &after).unwrap();
        assert!(!typed);
        assert_eq!((report.unchanged, report.changed), (1, 0));
        after.columns.push("id".into());
        assert!(compare_columns(&before, &after).is_err());
    }
    #[test]
    fn complex_comparison_keys_keep_punctuation_and_spaces() {
        assert_eq!(comparison_keys("tenant, id").unwrap(), ["tenant", "id"]);
        assert_eq!(comparison_keys(r#"["a,b"," c "]"#).unwrap(), ["a,b", " c "]);
        assert!(comparison_keys(r#"["a",1]"#).is_err());
    }
}
