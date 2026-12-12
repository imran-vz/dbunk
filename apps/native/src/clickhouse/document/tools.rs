//! These are inspectable queries. They open in a fresh tab so an operator's
//! existing SQL and results stay intact.
use super::*;

impl ClickHouseDocument {
    pub(super) fn server_tools(&self, cx: &Context<Self>) -> gpui::Div {
        crate::server_tools::menu(self.engine, cx, |this, title, sql, cx| {
            this.tools_visible = false;
            cx.emit(DocumentEvent::Tool(title, sql));
            cx.notify();
        })
    }

    pub fn open_tool(&mut self, sql: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((editor, _)) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_text(sql, window, cx));
            self.execute(sql.into(), None, cx);
        }
    }
}
