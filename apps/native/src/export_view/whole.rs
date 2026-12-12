//! A whole-table save always starts a fresh read on the same session.
//! Opening Export, changing formats and cancelling the picker never run SQL.
use super::*;
use crate::{grid_changes_view::Driver, style, ui};
use dbunk_lib::backend::table_stream;
use gpui::px;

const FORMATS: &[(StreamFormat, &str)] = &[
    (StreamFormat::Csv, "csv"),
    (StreamFormat::Tsv, "tsv"),
    (StreamFormat::JsonLines, "jsonl"),
    (StreamFormat::Xml, "xml"),
    (StreamFormat::Parquet, "parquet"),
    (StreamFormat::Json, "json"),
    (StreamFormat::Xlsx, "xlsx"),
];

#[derive(Clone)]
pub(super) struct Whole {
    pub(super) session: Driver,
    pub(super) namespace: String,
    pub(super) table: String,
    pub(super) format: usize,
    pub(super) compression: ExportCompression,
}

impl Whole {
    pub(super) fn compressed(&self) -> bool {
        FORMATS[self.format].0.compressed()
    }
    pub(super) fn parquet(&self) -> bool {
        matches!(FORMATS[self.format].0, StreamFormat::Parquet)
    }
    pub(super) async fn read(self, sink: table_stream::Sink) -> Result<(), String> {
        let Self {
            session,
            namespace,
            table,
            ..
        } = self;
        let stale = "Session changed. Refresh the table before exporting.";
        match session {
            Driver::SQLite(s) => s
                .export_table(s.ticket(), namespace, table, sink)
                .await
                .map_err(|e| e.to_string()),
            Driver::MySql(s, epoch) if s.data_epoch() == epoch => s
                .export_table(s.request_id(), namespace, table, sink)
                .await
                .map_err(|e| e.to_string()),
            Driver::Remote(s, epoch) if s.data_epoch() == Some(epoch) => {
                s.export_table(&namespace, &table, sink).await
            }
            Driver::ClickHouse(s, epoch) if s.data_epoch() == epoch => {
                s.export_table(&namespace, &table, sink).await
            }
            _ => Err(stale.into()),
        }
    }
}

enum Source {
    Live(Whole),
    Pinned(Arc<tables::PinnedTable>),
}

impl ExportView {
    pub(super) fn next_stream_format(&mut self) {
        if let Some(whole) = &mut self.whole {
            whole.format = (whole.format + 1) % FORMATS.len();
            if whole.compressed() && whole.compression == ExportCompression::Gzip {
                whole.compression = ExportCompression::None;
            }
        }
    }
    pub(super) fn whole_body(&self, cx: &Context<Self>) -> gpui::Div {
        let Some(whole) = &self.whole else {
            return div();
        };
        let (format, ext) = FORMATS[whole.format];
        let compression = format.compression_label(whole.compression);
        let notes = if ext == "parquet" {
            "Parquet · Nullable UTF-8 text columns with Snappy compression."
        } else if ext == "xlsx" {
            "One sheet per file · Text cells and blank NULLs · Up to 1,048,575 data rows."
        } else if ext == "json" {
            "UTF-8 JSON · One array of objects with strings or null."
        } else if ext == "xml" {
            "UTF-8 XML · Each row contains text cells and explicit nulls."
        } else if ext == "jsonl" {
            "UTF-8 JSON Lines · Values are strings or null."
        } else {
            r#"UTF-8 with headers · Unquoted \N means NULL. Text is quoted."#
        };
        let toolbar = ui::toolbar()
            .child(self.button(0, format!("Format: {ext}"), Action::Format, cx))
            .child(self.button(
                2,
                format!("Compression: {compression}"),
                Action::Compression,
                cx,
            ))
            .child(self.button(3, "Save whole table".into(), Action::Save, cx))
            .child(self.button(4, "Cancel export".into(), Action::Cancel, cx));
        let source =
            div()
                .id("whole-table-source")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(style::S4))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(format!("{}.{}", whole.namespace, whole.table)),
                )
                .child(div().child(
                    "Reads every row and column again, ignoring grid selection, page and sort.",
                ))
                .child(div().child(notes))
                .child(
                    div()
                        .text_color(style::dim())
                        .child("Cancelling can close a busy session. Existing files stay intact."),
                );
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .flex_1()
            .child(toolbar)
            .child(source)
    }

    pub(super) fn save_whole(&mut self, pinned: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (source, format, compression) = if pinned {
            let Some(pin) = self.host.pinned_table.lock().unwrap().clone() else {
                return;
            };
            (
                Source::Pinned(pin),
                StreamFormat::Csv,
                ExportCompression::None,
            )
        } else {
            let Some(whole) = self.whole.clone() else {
                return;
            };
            let (format, _) = FORMATS[whole.format];
            let compression = whole.compression;
            (Source::Live(whole), format, compression)
        };
        let name = format!(
            "{}.{}{}",
            if pinned { "pinned" } else { "table" },
            format.extension(),
            compression.suffix()
        );
        let picker = cx.prompt_for_new_path(std::path::Path::new("/tmp"), Some(&name));
        let token = files::Cancellation::default();
        self.busy = true;
        self.cancellation = Some(token.clone());
        self.status = "Choose a new export file".into();
        let host = self.host.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = match picker.await {
                Ok(Ok(Some(path))) if !token.is_cancelled() => {
                    this.update(cx, |this, cx| {
                        this.status = if pinned {
                            "Writing the pinned rows…"
                        } else {
                            "Exporting the whole table…"
                        }
                        .into();
                        cx.notify()
                    })
                    .ok();
                    let runtime = host.runtime.clone();
                    match host
                        .files
                        .start(&host.runtime, token.clone(), move |cancel| {
                            table_stream::export_with_compression(
                                &runtime,
                                &path,
                                format,
                                compression,
                                cancel,
                                |sink| async move {
                                    match source {
                                        Source::Live(whole) => whole.read(sink).await,
                                        Source::Pinned(pin) => pin.snapshot.replay(sink).await,
                                    }
                                },
                            )
                        }) {
                        Ok(job) => job
                            .finish()
                            .await
                            .map(|file| format!("Saved {} rows · {} bytes", file.rows, file.bytes)),
                        Err(e) => Err(e.to_owned()),
                    }
                }
                Ok(Ok(_)) => Ok("Export cancelled".into()),
                _ => Err("Export picker failed".into()),
            };
            this.update(cx, |this, cx| {
                this.busy = false;
                this.cancellation = None;
                this.status = result.unwrap_or_else(|e| format!("Export stopped: {e}"));
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
