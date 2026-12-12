//! Prompt for each side separately. Finder may reorder a multi-selection.
use super::*;
use dbunk_lib::backend::dataset;

use std::path::{Path, PathBuf};

enum Task {
    Compare(Vec<String>),
    Script {
        engine: &'static str,
        namespace: String,
        table: String,
        layout: Dataset,
    },
}

impl Task {
    fn run(
        self,
        paths: &[PathBuf],
        tab: bool,
        destination: &Path,
        cancel: &files::Cancellation,
    ) -> Result<String, String> {
        match self {
            Self::Compare(keys) => {
                let diff =
                    dataset::compare_files(&paths[0], &paths[1], &keys, tab, destination, cancel)?;
                Ok(format!(
                    "Report saved · {} added · {} missing · {} changed · {} unchanged",
                    diff.added, diff.missing, diff.changed, diff.unchanged
                ))
            }
            Self::Script {
                engine,
                namespace,
                table,
                layout,
            } => {
                let target = dataset::ScriptTarget {
                    engine,
                    namespace: &namespace,
                    table: &table,
                };
                let rows = dataset::file_insert_script(
                    &paths[0],
                    tab,
                    &layout,
                    target,
                    destination,
                    cancel,
                )?;
                Ok(format!(
                    "Saved {rows} statements for {engine}. Review before running."
                ))
            }
        }
    }
}

impl ExportView {
    fn file_task(&self, window: &mut Window, cx: &mut Context<Self>) -> Result<Task, String> {
        for field in self.exchange.fields() {
            if field.update(cx, |field, cx| field.composing(window, cx)) {
                return Err("Finish editing the field first".into());
            }
        }
        if self.exchange.mode == Mode::Insert {
            let (engine, namespace, table) = self.exchange.script_target(cx)?;
            let grid = &self.capture.data;
            let layout = Dataset {
                columns: grid.columns.clone(),
                types: grid.types.clone(),
                ..Default::default()
            };
            return Ok(Task::Script {
                engine,
                namespace,
                table,
                layout,
            });
        }
        let input = self.exchange.keys.read(cx).value(cx)?;
        let keys = exchange::comparison_keys(&input)?;
        if keys.is_empty() || keys.iter().any(String::is_empty) {
            return Err("Enter unique key columns before comparing files".into());
        }
        Ok(Task::Compare(keys))
    }

    pub(super) fn exchange_files(
        &mut self,
        tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task = match self.file_task(window, cx) {
            Ok(task) => task,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let (prompts, output, progress): (&[&str], _, _) = match &task {
            Task::Compare(_) => (
                &["Choose original file", "Choose new file"],
                "comparison.json",
                "Comparing files…",
            ),
            Task::Script { engine, .. } => (
                &["Choose input file"],
                if *engine == "Cassandra" {
                    "insert.cql"
                } else {
                    "insert.sql"
                },
                "Writing script…",
            ),
        };
        let token = files::Cancellation::default();
        self.cancellation = Some(token.clone());
        self.status = prompts[0].into();
        self.busy = true;
        self.exchange.lock(true, cx);
        let host = self.host.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let mut paths = Vec::new();
                for &label in prompts {
                    if token.is_cancelled() {
                        return Err("File operation cancelled".to_owned());
                    }
                    let picker = this
                        .update(cx, |_, cx| {
                            cx.prompt_for_paths(gpui::PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: Some(label.into()),
                            })
                        })
                        .map_err(|_| "Export closed")?;
                    let Some(path) = picker
                        .await
                        .map_err(|_| "File picker closed")?
                        .map_err(|_| "Could not open the file picker")?
                        .and_then(|paths| paths.into_iter().next())
                    else {
                        return Err("File operation cancelled".into());
                    };
                    paths.push(path);
                }
                if token.is_cancelled() {
                    return Err("File operation cancelled".into());
                }
                let picker = this
                    .update(cx, |_, cx| {
                        cx.prompt_for_new_path(std::path::Path::new("/tmp"), Some(output))
                    })
                    .map_err(|_| "Export closed")?;
                let Ok(Ok(Some(destination))) = picker.await else {
                    return Err("File operation cancelled".into());
                };
                if token.is_cancelled() {
                    return Err("File operation cancelled".into());
                }
                this.update(cx, |this, cx| {
                    this.status = progress.into();
                    cx.notify()
                })
                .map_err(|_| "Export closed")?;
                let job = host
                    .files
                    .start(&host.runtime, token.clone(), move |cancel| {
                        task.run(&paths, tab, &destination, cancel)
                    })?;
                job.finish().await.map(Arc::unwrap_or_clone)
            }
            .await;
            this.update(cx, |this, cx| {
                this.busy = false;
                this.cancellation = None;
                this.exchange.lock(false, cx);
                this.status = result.unwrap_or_else(|e| e);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
