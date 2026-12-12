//! The debugger runs through the same query session, policy and result grid
//! as the editor. Its ephemeral inputs never overwrite draft SQL or bindings.
use super::*;
use backend::pg_debug::DebugCommand;
use gpui::{Menu, MenuItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq, gpui::Action)]
#[action(namespace = native, no_json, no_register)]
pub(super) struct DebugAction(DebugCommand);

pub(crate) fn menu() -> MenuItem {
    use DebugCommand::*;
    let item = |name: &'static str, cmd| MenuItem::action(name, DebugAction(cmd));
    MenuItem::submenu(Menu::new("PL/pgSQL debugger").items([
        item("List routines and target PID", Targets),
        item("Listen for routine…", Listen),
        item("Wait for target", Wait),
        MenuItem::separator(),
        item("Step into", StepInto),
        item("Step over", StepOver),
        item("Continue", Continue),
        MenuItem::separator(),
        item("Call stack", Stack),
        item("Select frame…", SelectFrame),
        item("Variables", Variables),
        item("Source lines…", Source),
        item("Breakpoints", Breakpoints),
        item("Set breakpoint…", Add),
        item("Remove breakpoint…", Remove),
    ]))
}

pub(super) struct Input {
    action: DebugAction,
    pub(super) panel: Entity<QueryParameters>,
    _subscription: Subscription,
}

fn available(transaction: Option<&QueryTransactionSnapshot>) -> bool {
    matches!(
        transaction,
        Some(QueryTransactionSnapshot {
            mode: QueryTransactionMode::Autocommit,
            status: QueryTransactionStatus::Idle,
            pooling: ConnectionPooling::Direct | ConnectionPooling::SessionPooler,
            ..
        })
    )
}

impl Workbench {
    pub(super) fn debug_action(
        &mut self,
        action: &DebugAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.document.is_none()
            || self.closing
            || self.execution.is_some()
            || self.transaction_pending
            || self.query_changes_blocked(cx)
        {
            self.status = "Finish the current query or edit before debugging".into();
            cx.notify();
            return;
        }
        if !self.connected || !available(self.transaction.as_ref()) {
            self.status =
                "Debugging needs an idle, session-bound connection in autocommit mode".into();
            cx.notify();
            return;
        }
        let command = action.0;
        if self.query_policy.read_only && command != DebugCommand::Targets {
            self.status = "Debugging is unavailable on read-only connections".into();
            cx.notify();
            return;
        }
        let sql = command.sql();
        let parameters = if command.needs_input() {
            if self
                .debug_input
                .as_ref()
                .is_none_or(|input| input.action != *action)
            {
                let label = match command {
                    DebugCommand::Listen => "Listen for routine",
                    DebugCommand::SelectFrame => "Select frame",
                    DebugCommand::Source => "Show source",
                    DebugCommand::Add => "Set breakpoint",
                    DebugCommand::Remove => "Remove breakpoint",
                    _ => unreachable!(),
                };
                let panel = cx.new(|cx| QueryParameters::debug(label, window, cx));
                let subscription =
                    cx.subscribe_in(&panel, window, |this, entity, event, window, cx| {
                        let Some(input) = &this.debug_input else {
                            return;
                        };
                        if &input.panel != entity {
                            return;
                        }
                        let action = input.action;
                        match event {
                            ParametersEvent::ApplyDebug => this.debug_action(&action, window, cx),
                            ParametersEvent::Close => {
                                this.debug_input = None;
                                window.focus(&this.editor.focus_handle(cx), cx);
                                cx.notify();
                            }
                            ParametersEvent::Changed => this.invalidate_review(cx),
                        }
                    });
                self.debug_input = Some(Input {
                    panel,
                    action: *action,
                    _subscription: subscription,
                });
            }
            let panel = &self.debug_input.as_ref().unwrap().panel;
            match panel.update(cx, |panel, cx| panel.prepare(sql, window, cx)) {
                Ok((Some(values), _))
                    if values
                        .iter()
                        .all(|v| v.value.as_ref().is_some_and(|s| s.parse::<u32>().is_ok())) =>
                {
                    Some(values)
                }
                _ => {
                    self.status = if command == DebugCommand::Listen {
                        "Enter the routine OID and PID from a second query tab on this database"
                    } else {
                        "Enter whole numbers for the debugger command"
                    }
                    .into();
                    panel.update(cx, |panel, cx| panel.focus(window, cx));
                    cx.notify();
                    return;
                }
            }
        } else {
            None
        };
        self.debug_input = None;
        window.focus(&self.editor.focus_handle(cx), cx);
        self.submit_statement(sql.to_owned(), None, parameters, None, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn debugger_refuses_transaction_pooling_and_open_transactions() {
        let mut tx = QueryTransactionSnapshot {
            pooling: ConnectionPooling::Direct,
            mode: QueryTransactionMode::Autocommit,
            status: QueryTransactionStatus::Idle,
            ..Default::default()
        };
        assert!(available(Some(&tx)));
        tx.pooling = ConnectionPooling::TransactionPooler;
        assert!(!available(Some(&tx)));
        tx.pooling = ConnectionPooling::SessionPooler;
        tx.status = QueryTransactionStatus::Active;
        assert!(!available(Some(&tx)));
        assert!(!available(None));
    }
}
