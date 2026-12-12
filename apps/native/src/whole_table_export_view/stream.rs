//! Pick before connecting. Only the current table worker can supply the
//! document. Cancellation and shutdown both fence temporary-file publication.
use super::*;
use dbunk_lib::backend::{Backend, data::DataDocument, table_stream};
use std::{path::PathBuf, sync::Weak};

#[derive(Clone)]
pub struct StreamRequest {
    pub target: TableExportRequest,
    connection: String,
    pub cancel: files::Cancellation,
    path: PathBuf,
    format: table_stream::Format,
    compression: ExportCompression,
    host: Weak<Host>,
}

struct Stop(files::Cancellation);
impl Drop for Stop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl StreamRequest {
    pub async fn run(self, backend: Backend, document: DataDocument) -> Result<(u64, u64), String> {
        let _stop = Stop(self.cancel.clone());
        if document.connection_id() != self.connection {
            return Err("The connection changed. Open the table again.".into());
        }
        if self.cancel.is_cancelled() {
            return Err("Export cancelled".into());
        }
        let host = self.host.upgrade().ok_or("Application is closing")?;
        let runtime = host.runtime.clone();
        let job = host
            .files
            .start(&host.runtime, self.cancel, move |cancel| {
                table_stream::export_with_compression(
                    &runtime,
                    &self.path,
                    self.format,
                    self.compression,
                    cancel,
                    |sink| async move {
                        backend
                            .stream_table_export(&document, self.target, sink)
                            .await
                            .map_err(|error| match error {
                                dbunk_lib::backend::data::DataError::Catalog(reason) => {
                                    reason.to_string()
                                }
                                _ => "The table document is no longer available".to_owned(),
                            })
                    },
                )
            })?;
        drop(host);
        let output = job.finish().await?;
        Ok((output.rows, output.bytes))
    }
}

impl WholeTableExportView {
    pub(super) fn pick_stream(
        &mut self,
        format: table_stream::Format,
        options: ExportOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let compression = options.compression;
        let name = format!(
            "table.{}{}",
            model::extension(options.format),
            compression.suffix()
        );
        let picker = cx.prompt_for_new_path(std::path::Path::new("/tmp"), Some(&name));
        let cancel = files::Cancellation::default();
        self.cancellation = Some(cancel.clone());
        self.saving = true;
        self.streaming = true;
        self.stream_serial = self.stream_serial.wrapping_add(1);
        let serial = self.stream_serial;
        let target = self.request();
        let host = Arc::downgrade(&self.host);
        cx.spawn_in(window, async move |this, cx| {
            let choice = picker.await;
            this.update_in(cx, |this, _, cx| {
                if !this.streaming || this.stream_serial != serial {
                    return;
                }
                let detail = match choice {
                    Ok(Ok(Some(path)))
                        if !cancel.is_cancelled()
                            && this.ready
                            && this.editable
                            && !this.reading =>
                    {
                        this.status = "Streaming committed rows to a new file".into();
                        cx.emit(WholeExportEvent::Stream(StreamRequest {
                            target,
                            connection: this.connection.clone(),
                            cancel,
                            path,
                            format,
                            compression,
                            host,
                        }));
                        cx.notify();
                        return;
                    }
                    Ok(Ok(Some(_))) if !cancel.is_cancelled() => {
                        "Table unavailable. Reconnect or wait for the current read."
                    }
                    Ok(Ok(_)) => "Export cancelled",
                    _ => "Export picker failed",
                };
                this.finish_stream(detail.into(), cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn finish_stream(&mut self, message: String, cx: &mut Context<Self>) {
        if self.streaming {
            self.streaming = false;
            self.saving = false;
            self.cancellation = None;
            self.status = message;
            cx.notify();
        }
    }

    pub fn disconnect_stream(&mut self, cx: &mut Context<Self>) {
        if self.streaming {
            if let Some(token) = &self.cancellation {
                token.cancel();
            }
            self.finish_stream(
                "Disconnected during export. Check the destination before retrying.".into(),
                cx,
            );
        }
    }
}
