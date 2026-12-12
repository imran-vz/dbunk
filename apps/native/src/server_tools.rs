//! A bounded menu of read-only, inspectable queries. The owning workspace
//! chooses where to open a result and always runs through its query policy.
use crate::{style, ui};
use gpui::{Context, Div, div, prelude::*, px};

pub fn menu<V: 'static>(
    engine: &str,
    cx: &Context<V>,
    select: fn(&mut V, &'static str, &'static str, &mut Context<V>),
) -> Div {
    let mut list = div()
        .id("server-tools-list")
        .flex()
        .flex_wrap()
        .gap(px(style::S3))
        .p(px(style::S3))
        .max_h(px(144.))
        .overflow_y_scroll()
        .bg(style::panel());
    for (title, sql) in dbunk_lib::backend::server_tools::server_tools(engine) {
        list = list.child(
            ui::tool_button(title, title, None, true, false)
                .tab_index(0)
                .on_click(cx.listener(move |this, _, _, cx| select(this, title, sql, cx))),
        );
    }
    div().flex_none().child(list)
}
