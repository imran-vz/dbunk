//! The grid owns the draft, the database sessions and the review lifetime.
//! File parsing, SQL generation and paging run on tracked file workers.
use super::*;
use dbunk_lib::backend::grid_changes::{Approved, FileImport, ImportPage};
use std::sync::Mutex;

pub(super) enum Approval {
    Rows(Approved),
    File {
        review: Arc<FileImport>,
        index: usize,
    },
}

pub(super) struct StopImport(pub(super) Cancellation);
impl Drop for StopImport {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl GridChanges {
    pub(super) fn review_file(
        &mut self,
        pinned: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(edit), Some(driver)) = (&mut self.edit, self.session.clone()) else {
            return;
        };
        if self.run.is_some()
            || edit.kind != Edit::Insert
            || edit.review.is_some()
            || edit.loading.is_some()
        {
            return;
        }
        let Some(range) = edit.range.clone() else {
            return;
        };
        if range.update(cx, |f, cx| f.composing(window, cx))
            || edit.input.update(cx, |f, cx| f.composing(window, cx))
        {
            return;
        }
        let selection = match range.read(cx).value(cx) {
            Ok(s) => s,
            Err(e) => return self.edit_error(e.into(), cx),
        };
        let pin = if pinned {
            let source = self.host.pinned_table.lock().unwrap().clone();
            if source.is_none() {
                return self.edit_error("Pin a whole table in Export first".into(), cx);
            }
            source
        } else {
            None
        };
        let source_label = pin.as_ref().map(|p| p.label.clone());
        let picker = (!pinned).then(|| {
            cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            })
        });
        let token = Cancellation::default();
        edit.loading = Some(token.clone());
        let input = edit.input.clone();
        let tab = edit.tab;
        let namespace = self.namespace.clone();
        let table = self.table.clone();
        let host = self.host.clone();
        input.update(cx, |f, cx| f.set_readonly(true, cx));
        range.update(cx, |f, cx| f.set_readonly(true, cx));
        self.error = None;
        self.status = "Checking every selected row before import…".into();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result: Result<_, String> = async {
                let path = if let Some(picker) = picker {
                    picker
                        .await
                        .map_err(|_| "Picker closed")?
                        .map_err(|_| "Could not open the file picker")?
                        .and_then(|paths| paths.into_iter().next())
                } else {
                    None
                };
                if path.is_none() && pin.is_none() {
                    return Ok(None);
                }
                if token.is_cancelled() {
                    return Ok(None);
                }
                // Take the spool out of the shared worker receipt immediately.
                // A discarded review must not retain a session until the next job.
                let job = host.files.start(&host.runtime, token, move |cancel| {
                    let review = match (pin, path) {
                        (Some(pin), None) => FileImport::review_pin(
                            driver,
                            namespace,
                            table,
                            &pin.snapshot,
                            &selection,
                            cancel,
                        )?,
                        (None, Some(path)) => FileImport::review(
                            driver, namespace, table, &path, tab, &selection, cancel,
                        )?,
                        _ => return Err("Choose a single source".into()),
                    };
                    let first = review.page(0)?;
                    Ok(Mutex::new(Some((Arc::new(review), first))))
                })?;
                let value = job.finish().await?;
                let output = value.lock().map_err(|_| "File review interrupted")?.take();
                Ok(output)
            }
            .await;
            this.update(cx, |this, cx| {
                let Some(edit) = this.edit.as_mut().filter(|e| e.input == input) else {
                    return;
                };
                edit.loading = None;
                input.update(cx, |f, cx| f.set_readonly(false, cx));
                range.update(cx, |f, cx| f.set_readonly(false, cx));
                match result {
                    Ok(Some((review, first))) => {
                        this.show_import(review, 0, &first, cx);
                        if let Some(label) = source_label {
                            this.status = format!("From {label} · {}", this.status);
                        }
                    }
                    Ok(None) => this.status = "File selection cancelled".into(),
                    Err(e) => this.edit_error(e, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn show_import(
        &mut self,
        review: Arc<FileImport>,
        index: usize,
        page: &ImportPage,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.edit.as_mut() else {
            return;
        };
        self.status = format!(
            "Showing rows {} to {}. Import applies all {} rows. Confirmed batches stay committed.",
            page.first,
            page.last,
            review.rows()
        );
        self.error = None;
        edit.review = Some((Approval::File { review, index }, page.sql.clone().into()));
        cx.notify();
    }

    pub(super) fn import_page(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(edit) = self.edit.as_mut() else {
            return;
        };
        let Some((Approval::File { review, .. }, _)) = &edit.review else {
            return;
        };
        if self.run.is_some() || edit.loading.is_some() || index >= review.batches() {
            return;
        }
        let input = edit.input.clone();
        let review = review.clone();
        let cancel = Cancellation::default();
        let file = review.clone();
        let job = match self
            .host
            .files
            .start(&self.host.runtime, cancel.clone(), move |_| {
                file.page(index)
            }) {
            Ok(job) => job,
            Err(e) => return self.edit_error(e.into(), cx),
        };
        edit.loading = Some(cancel);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let page = job.finish().await;
            this.update(cx, |this, cx| {
                let Some(edit) = this.edit.as_mut().filter(|e| e.input == input) else {
                    return;
                };
                edit.loading = None;
                match page {
                    Ok(page) => this.show_import(review, index, &page, cx),
                    Err(e) => this.edit_error(e, cx),
                }
            })
            .ok();
        })
        .detach();
    }
}
