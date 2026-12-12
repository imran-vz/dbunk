//! These are inspectable queries. They open in a fresh tab so an operator's
//! existing SQL and results stay intact.
use super::*;
use dbunk_lib::backend::server_tools::server_tools;

impl ClickHouseDocument {
    pub(super) fn server_tools(&self, cx: &Context<Self>) -> gpui::Div {
        let mut list = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(px(style::S3))
            .p(px(style::S3))
            .bg(style::panel());
        for (name, sql) in server_tools(self.engine) {
            list = list.child(ui::tool_button(name, name, None, true, false).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.tools_visible = false;
                    cx.emit(DocumentEvent::Tool(name, sql));
                    cx.notify();
                }),
            ));
        }
        list
    }

    pub fn open_tool(&mut self, sql: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((editor, _)) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_text(sql, window, cx));
            self.execute(sql.into(), None, cx);
        }
    }
}
