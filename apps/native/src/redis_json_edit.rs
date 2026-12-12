//! Value, JSON and module edits use the same bounded field, review and apply controls as
//! grid changes. Keep replacement data out of the console and its history.
use super::*;
use crate::bounded_field::Field;
use dbunk_lib::backend::{
    RedisEntryReview, RedisJsonDocument, RedisJsonReview, RedisModuleEdit, RedisModuleReview,
    RedisSampleReview,
};

enum Target {
    Entry {
        index: usize,
        label: &'static str,
    },
    Json,
    Module(RedisModuleEdit),
    Sample {
        index: usize,
        timestamp: i64,
        original: String,
    },
}

enum Review {
    Entry(RedisEntryReview),
    Json(RedisJsonReview),
    Module(RedisModuleReview),
    Sample(RedisSampleReview),
}

impl Review {
    fn preview(&self) -> String {
        match self {
            Self::Entry(review) => review.command(),
            Self::Json(review) => review.replacement().to_owned(),
            Self::Sample(review) => review.command(),
            Self::Module(review) if review.may_displace() => {
                format!(
                    "This item may displace a ranked item.\n{}",
                    review.command()
                )
            }
            Self::Module(review) => review.command(),
        }
    }
}

pub(super) struct Draft {
    input: Entity<Field>,
    extra: Option<(&'static str, Entity<Field>)>,
    target: Target,
    review: Option<Review>,
    busy: bool,
    error: Option<String>,
}

pub(super) fn module_action(kind: RedisModuleEdit) -> &'static str {
    match kind {
        RedisModuleEdit::Bloom | RedisModuleEdit::Cuckoo => "Add item",
        RedisModuleEdit::CountMin => "Increment count",
        RedisModuleEdit::TopK => "Add or increment item",
        RedisModuleEdit::TDigest => "Add observation",
        RedisModuleEdit::TimeSeries => "Add sample",
        RedisModuleEdit::Stream => "Append entry",
    }
}

enum ModuleInput {
    Item { value: String, amount: Option<u32> },
    InsertSample { value: String, timestamp: i64 },
}

impl Draft {
    fn set_readonly(&self, readonly: bool, cx: &mut Context<RedisWorkspace>) {
        self.input.update(cx, |f, cx| f.set_readonly(readonly, cx));
        if let Some((_, field)) = &self.extra {
            field.update(cx, |f, cx| f.set_readonly(readonly, cx));
        }
    }

    fn module_values(&self, kind: RedisModuleEdit, cx: &App) -> Result<ModuleInput, &'static str> {
        let value = self.input.read(cx).value(cx)?;
        let extra = self
            .extra
            .as_ref()
            .map(|(_, f)| f.read(cx).value(cx))
            .transpose()?;
        match kind {
            RedisModuleEdit::CountMin | RedisModuleEdit::TopK => {
                let amount = extra
                    .and_then(|v| v.parse().ok())
                    .ok_or("Enter a positive increment")?;
                Ok(ModuleInput::Item {
                    value,
                    amount: Some(amount),
                })
            }
            RedisModuleEdit::TimeSeries => {
                let timestamp = extra
                    .and_then(|v| v.parse().ok())
                    .ok_or("Enter a timestamp in milliseconds")?;
                Ok(ModuleInput::InsertSample { value, timestamp })
            }
            _ => Ok(ModuleInput::Item {
                value,
                amount: None,
            }),
        }
    }
}

impl RedisWorkspace {
    pub(super) fn edit_module(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        if tab.edit.is_some()
            || tab.generation != self.generation
            || self.policy.is_none_or(|policy| policy.read_only)
        {
            return;
        }
        let KeyState::Loaded { inspection, .. } = &tab.state else {
            return;
        };
        let Some(kind) = inspection.module_edit() else {
            return;
        };
        let (label, limit) = match kind {
            RedisModuleEdit::TimeSeries => ("Sample value", 128),
            RedisModuleEdit::Stream => ("Field and value pairs (JSON)", 4096),
            RedisModuleEdit::TDigest => ("Observation", 128),
            _ => ("Item", 4096),
        };
        let input = cx.new(|cx| {
            Field::new(
                label,
                limit,
                kind == RedisModuleEdit::Stream,
                String::new(),
                window,
                cx,
            )
        });
        tab.appended_id = None;
        let extra = match kind {
            RedisModuleEdit::CountMin | RedisModuleEdit::TopK => Some(("Increment", "1", 7)),
            RedisModuleEdit::TimeSeries => Some(("Timestamp (ms)", "", 16)),
            _ => None,
        }
        .map(|(label, initial, limit)| {
            (
                label,
                cx.new(|cx| Field::new(label, limit, false, initial.into(), window, cx)),
            )
        });
        window.focus(&input.focus_handle(cx), cx);
        tab.edit = Some(Draft {
            target: Target::Module(kind),
            input,
            extra,
            review: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    pub(super) fn edit_json(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        if tab.edit.is_some()
            || tab.generation != self.generation
            || self.policy.is_none_or(|policy| policy.read_only)
        {
            return;
        }
        let KeyState::Loaded { inspection, .. } = &tab.state else {
            return;
        };
        let RedisKeyValue::Json(document) = &inspection.value else {
            return;
        };
        if document.text().len() > document.edit_limit() {
            return;
        }
        let input = cx.new(|cx| {
            Field::new(
                "Replacement JSON",
                document.edit_limit(),
                true,
                document.text().to_owned(),
                window,
                cx,
            )
        });
        window.focus(&input.focus_handle(cx), cx);
        tab.edit = Some(Draft {
            target: Target::Json,
            input,
            extra: None,
            review: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    pub(super) fn edit_entry(
        &mut self,
        id: u64,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.keys.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if tab.generation != self.generation
            || self.session.is_none()
            || tab.edit.is_some()
            || self.policy.is_none_or(|p| p.read_only)
        {
            return;
        }
        let KeyState::Loaded { inspection, .. } = &tab.state else {
            return;
        };
        let Some((label, original)) = inspection.entry(index) else {
            return;
        };
        let input =
            cx.new(|cx| Field::new(label, 64 * 1024, true, original.to_owned(), window, cx));
        window.focus(&input.focus_handle(cx), cx);
        tab.edit = Some(Draft {
            target: Target::Entry { index, label },
            input,
            extra: None,
            review: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    pub(super) fn edit_sample(
        &mut self,
        id: u64,
        index: usize,
        timestamp: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        if tab.edit.is_some()
            || tab.generation != self.generation
            || self.policy.is_none_or(|policy| policy.read_only)
        {
            return;
        }
        let KeyState::Loaded { inspection, .. } = &tab.state else {
            return;
        };
        let Some((stamp, original)) = inspection.sample(index) else {
            return;
        };
        if stamp != timestamp {
            return;
        }
        let input =
            cx.new(|cx| Field::new("Sample value", 128, false, original.to_owned(), window, cx));
        window.focus(&input.focus_handle(cx), cx);
        tab.edit = Some(Draft {
            target: Target::Sample {
                index,
                timestamp,
                original: original.to_owned(),
            },
            input,
            extra: None,
            review: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    fn review_edit(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        let KeyState::Loaded { inspection, .. } = &tab.state else {
            return;
        };
        if tab.generation != self.generation {
            return;
        }
        if edit.busy
            || edit.review.is_some()
            || edit
                .input
                .update(cx, |field, cx| field.composing(window, cx))
            || edit
                .extra
                .as_ref()
                .is_some_and(|(_, f)| f.update(cx, |field, cx| field.composing(window, cx)))
        {
            return;
        }
        if let Target::Module(kind) = &edit.target {
            let input = match edit.module_values(*kind, cx) {
                Ok(values) => values,
                Err(reason) => {
                    edit.error = Some(reason.into());
                    cx.notify();
                    return;
                }
            };
            edit.set_readonly(true, cx);
            edit.busy = true;
            edit.error = None;
            let inspection = inspection.clone();
            self.spawn(
                cx,
                move |session| async move {
                    match input {
                        ModuleInput::InsertSample { value, timestamp } => {
                            session
                                .review_insert_sample(&inspection, timestamp, value)
                                .await
                        }
                        ModuleInput::Item { value, amount } => {
                            session.review_module(&inspection, value, amount).await
                        }
                    }
                },
                move |this, result, cx| {
                    let Some(edit) = this
                        .keys
                        .iter_mut()
                        .find(|tab| tab.id == id)
                        .and_then(|tab| tab.edit.as_mut())
                    else {
                        return;
                    };
                    edit.busy = false;
                    match result {
                        Ok(review) => edit.review = Some(Review::Module(review)),
                        Err(error) => {
                            edit.set_readonly(false, cx);
                            edit.error = Some(error.to_string());
                        }
                    }
                },
            );
            cx.notify();
            return;
        }
        let result = edit
            .input
            .read(cx)
            .value(cx)
            .map_err(str::to_owned)
            .and_then(|value| {
                match (&edit.target, &inspection.value) {
                    (Target::Entry { index, .. }, _) => session
                        .review_entry(inspection, *index, value)
                        .map(Review::Entry),
                    (Target::Json, RedisKeyValue::Json(document)) => {
                        session.review_json(document, value).map(Review::Json)
                    }
                    (Target::Sample { index, .. }, RedisKeyValue::Module(_)) => session
                        .review_sample(inspection, *index, value)
                        .map(Review::Sample),
                    _ => return Err("Refresh the key before editing".to_owned()),
                }
                .map_err(|e| e.to_string())
            });
        match result {
            Ok(review) => {
                edit.set_readonly(true, cx);
                edit.review = Some(review);
                edit.error = None;
            }
            Err(error) => edit.error = Some(error),
        }
        cx.notify();
    }

    fn apply_edit(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        if tab.generation != self.generation || self.session.is_none() {
            return;
        }
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        if edit.busy {
            return;
        }
        let Some(review) = edit.review.take() else {
            return;
        };
        edit.busy = true;
        self.spawn(
            cx,
            move |session| async move {
                match review {
                    Review::Entry(review) => session.apply_entry(review).await.map(|_| None),
                    Review::Json(review) => session.apply_json(review).await.map(|_| None),
                    Review::Module(review) => session.apply_module_with_id(review).await,
                    Review::Sample(review) => session.apply_sample(review).await.map(|_| None),
                }
            },
            move |this, result, cx| {
                let Some(tab) = this.keys.iter_mut().find(|tab| tab.id == id) else {
                    if let Err(error) = result {
                        this.note(Tone::Error, error.to_string());
                    }
                    return;
                };
                match result {
                    Ok(entry_id) => {
                        tab.edit = None;
                        this.load_key_after_edit(id, entry_id, cx);
                    }
                    Err(RedisSessionError::Lost(_)) => {
                        tab.edit = None;
                        tab.state = KeyState::Failed(
                            "Connection lost. Check the key and expiry before retrying".into(),
                        );
                    }
                    Err(error) => {
                        if let Some(edit) = &mut tab.edit {
                            edit.busy = false;
                            edit.error = Some(error.to_string());
                            edit.set_readonly(false, cx);
                        }
                    }
                }
            },
        );
        cx.notify();
    }

    pub(super) fn edit_controls(&self, id: u64, edit: &Draft, cx: &Context<Self>) -> gpui::Div {
        let (title, review_label, height) = match &edit.target {
            Target::Module(kind) => {
                let title = if edit.busy {
                    "Working…".to_owned()
                } else if let Some(Review::Module(review)) = &edit.review {
                    match review.count() {
                        Some(count) => format!("Current estimate {count} · Keep expiry"),
                        None => "Keep current expiry".to_owned(),
                    }
                } else {
                    match kind {
                        RedisModuleEdit::Bloom | RedisModuleEdit::Cuckoo => "New item",
                        RedisModuleEdit::CountMin | RedisModuleEdit::TopK => "Item",
                        RedisModuleEdit::TDigest => "Observation",
                        RedisModuleEdit::TimeSeries => "Sample value",
                        RedisModuleEdit::Stream => r#"Pairs as JSON · [["kind","sale"]]"#,
                    }
                    .to_owned()
                };
                let height = if *kind == RedisModuleEdit::Stream {
                    88.
                } else {
                    style::FIELD
                };
                (title, "Review change", height)
            }

            Target::Entry { label, .. } => (
                if edit.busy {
                    "Applying change…".to_owned()
                } else if edit.review.is_some() {
                    "Keep current expiry".to_owned()
                } else {
                    label.to_string()
                },
                "Review value",
                68.,
            ),
            Target::Json => (
                if edit.busy {
                    "Applying JSON.SET…"
                } else if edit.review.is_some() {
                    "JSON.SET · Keep current expiry"
                } else {
                    "Replacement JSON"
                }
                .to_owned(),
                "Review JSON",
                104.,
            ),
            Target::Sample {
                timestamp,
                original,
                ..
            } => (
                if edit.busy {
                    "Applying TS.ADD…".to_owned()
                } else {
                    format!("{timestamp} ms · Current value {original}")
                },
                "Review value",
                style::FIELD,
            ),
        };
        let mut body = div().flex_none().flex().flex_col();
        let mut bar = ui::toolbar().child(title).child(ui::grow()).child(
            ui::button(
                "redis-json-discard",
                "Discard",
                ui::Variant::Ghost,
                !edit.busy,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(tab) = this.keys.iter_mut().find(|tab| tab.id == id)
                    && tab.edit.as_ref().is_some_and(|edit| !edit.busy)
                {
                    tab.edit = None;
                    cx.notify();
                }
            })),
        );
        if let Some(review) = &edit.review {
            bar = bar
                .child(
                    ui::tool_button("redis-json-revise", "Edit", None, true, false).on_click(
                        cx.listener(move |this, _, window, cx| {
                            if let Some(edit) = this
                                .keys
                                .iter_mut()
                                .find(|tab| tab.id == id)
                                .and_then(|tab| tab.edit.as_mut())
                                && !edit.busy
                            {
                                edit.review = None;
                                edit.set_readonly(false, cx);
                                window.focus(&edit.input.focus_handle(cx), cx);
                                cx.notify();
                            }
                        }),
                    ),
                )
                .child(
                    ui::tool_button_accent("redis-json-apply", "Apply changes", None, true)
                        .on_click(cx.listener(move |this, _, _, cx| this.apply_edit(id, cx))),
                );
            body = body.child(
                div()
                    .id(("redis-json-preview", id))
                    .max_h(px(160.))
                    .overflow_scroll()
                    .p(px(style::S4))
                    .font_family(style::MONO)
                    .text_size(px(style::FONT_DATA))
                    .child(review.preview()),
            );
        } else {
            bar = bar.child(
                ui::tool_button_accent("redis-json-review", review_label, None, !edit.busy)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.review_edit(id, window, cx)),
                    ),
            );
            body = body.child(
                ui::field()
                    .h(px(height))
                    .m(px(style::S3))
                    .font_family(style::MONO)
                    .child(edit.input.clone()),
            );
            if let Some((label, field)) = &edit.extra {
                body = body.child(
                    ui::toolbar().child(*label).child(
                        ui::field()
                            .h(px(style::FIELD))
                            .flex_1()
                            .font_family(style::MONO)
                            .child(field.clone()),
                    ),
                );
            }
        }
        body.child(bar)
            .when_some(edit.error.as_ref(), |body, error| {
                body.child(ui::error_banner(("redis-json-error", id), error.clone()))
            })
    }

    pub(super) fn json_body(
        &self,
        tab: &KeyTab,
        document: &RedisJsonDocument,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = tab.id;
        let mut body = div().flex_1().min_h_0().flex().flex_col();
        if let Some(edit) = &tab.edit {
            body = body.child(self.edit_controls(id, edit, cx)).child(
                div()
                    .p(px(style::S3))
                    .text_color(style::dim())
                    .child("Original JSON"),
            );
        } else if document.text().len() > document.edit_limit() {
            body = body.child(
                div()
                    .p(px(style::S3))
                    .text_color(style::dim())
                    .child("This document exceeds the edit limit"),
            );
        }
        body.child(
            div()
                .id(("redis-json-document", id))
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .p(px(style::S4))
                .font_family(style::MONO)
                .text_size(px(style::FONT_DATA))
                .text_color(style::text())
                .child(redis_model::json_display(document.text())),
        )
        .into_any_element()
    }
}
