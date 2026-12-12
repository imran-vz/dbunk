//! RedisJSON uses the same bounded field, review and apply controls as
//! grid changes. Keep replacement data out of the console and its history.
use super::*;
use crate::bounded_field::Field;
use dbunk_lib::backend::{RedisJsonDocument, RedisJsonReview};

pub(super) struct Draft {
    input: Entity<Field>,
    review: Option<RedisJsonReview>,
    busy: bool,
    error: Option<String>,
}

impl RedisWorkspace {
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
        let KeyState::Loaded(RedisKeyInspection {
            value: RedisKeyValue::Json(document),
            ..
        }) = &tab.state
        else {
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
            input,
            review: None,
            busy: false,
            error: None,
        });
        cx.notify();
    }

    fn review_json(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(tab) = self.keys.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        let Some(edit) = tab.edit.as_mut() else {
            return;
        };
        let KeyState::Loaded(RedisKeyInspection {
            value: RedisKeyValue::Json(document),
            ..
        }) = &tab.state
        else {
            return;
        };
        if edit.busy
            || edit.review.is_some()
            || edit
                .input
                .update(cx, |field, cx| field.composing(window, cx))
        {
            return;
        }
        let result = edit
            .input
            .read(cx)
            .value(cx)
            .map_err(str::to_owned)
            .and_then(|value| {
                session
                    .review_json(document, value)
                    .map_err(|e| e.to_string())
            });
        match result {
            Ok(review) => {
                edit.input
                    .update(cx, |field, cx| field.set_readonly(true, cx));
                edit.review = Some(review);
                edit.error = None;
            }
            Err(error) => edit.error = Some(error),
        }
        cx.notify();
    }

    fn apply_json(&mut self, id: u64, cx: &mut Context<Self>) {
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
            move |session| async move { session.apply_json(review).await },
            move |this, result, cx| {
                let Some(tab) = this.keys.iter_mut().find(|tab| tab.id == id) else {
                    if let Err(error) = result {
                        this.note(Tone::Error, error.to_string());
                    }
                    return;
                };
                match result {
                    Ok(()) => {
                        tab.edit = None;
                        this.load_key(id, cx);
                    }
                    Err(RedisSessionError::Lost(_)) => {
                        tab.edit = None;
                        tab.state = KeyState::Failed(
                            "Connection lost. Check the document and expiry before retrying".into(),
                        );
                    }
                    Err(error) => {
                        if let Some(edit) = &mut tab.edit {
                            edit.busy = false;
                            edit.error = Some(error.to_string());
                            edit.input
                                .update(cx, |field, cx| field.set_readonly(false, cx));
                        }
                    }
                }
            },
        );
        cx.notify();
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
            let mut bar = ui::toolbar()
                .child(if edit.busy {
                    "Applying JSON.SET…"
                } else if edit.review.is_some() {
                    "JSON.SET · Keep current expiry"
                } else {
                    "Replacement JSON"
                })
                .child(ui::grow())
                .child(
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
                                    edit.input
                                        .update(cx, |field, cx| field.set_readonly(false, cx));
                                    window.focus(&edit.input.focus_handle(cx), cx);
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .child(
                        ui::tool_button_accent("redis-json-apply", "Apply changes", None, true)
                            .on_click(cx.listener(move |this, _, _, cx| this.apply_json(id, cx))),
                    );
                body = body.child(
                    div()
                        .id(("redis-json-preview", id))
                        .max_h(px(160.))
                        .overflow_scroll()
                        .p(px(style::S4))
                        .font_family(style::MONO)
                        .text_size(px(style::FONT_DATA))
                        .child(review.replacement().to_owned()),
                );
            } else {
                bar = bar.child(
                    ui::tool_button_accent("redis-json-review", "Review JSON", None, !edit.busy)
                        .on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.review_json(id, window, cx)
                            }),
                        ),
                );
                body = body.child(
                    ui::field()
                        .h(px(104.))
                        .m(px(style::S3))
                        .font_family(style::MONO)
                        .child(edit.input.clone()),
                );
            }
            body = body
                .child(bar)
                .when_some(edit.error.as_ref(), |body, error| {
                    body.child(ui::error_banner(("redis-json-error", id), error.clone()))
                })
                .child(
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
