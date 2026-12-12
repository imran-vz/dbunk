//! The session of one [`super::workspace::ClickHouseWorkspace`]. Connect and
//! disconnect are explicit; a transport failure seen by any document marks
//! the session failed and leaves reconnecting to the user.
use super::driver::TabularSession;
use super::session_model::SessionModel;
use crate::{controller::Host, document_view::ConnectionPhase};
use gpui::{Context, EventEmitter, Task};
use std::{collections::HashMap, sync::Arc};

/// Some connection's phase or session changed.
pub struct SessionsChanged;

pub struct ClickHouseSessions {
    host: Arc<Host>,
    pub engine: &'static str,
    model: SessionModel<TabularSession>,
    /// One settling task per connection; a newer attempt replaces it.
    attempts: HashMap<String, Task<()>>,
}
impl EventEmitter<SessionsChanged> for ClickHouseSessions {}

impl ClickHouseSessions {
    pub fn new(host: Arc<Host>, engine: &'static str) -> Self {
        Self {
            host,
            engine,
            model: SessionModel::default(),
            attempts: HashMap::new(),
        }
    }

    pub fn phase(&self, id: &str) -> ConnectionPhase {
        if self
            .model
            .session(id)
            .is_some_and(|session| session.closed())
        {
            return ConnectionPhase::Failed("Session closed. Reconnect to continue".into());
        }
        self.model.phase(id)
    }

    pub fn session(&self, id: &str) -> Option<TabularSession> {
        self.model.session(id)
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        cx.emit(SessionsChanged);
        cx.notify();
    }

    fn close(&self, sessions: impl IntoIterator<Item = TabularSession>) {
        for session in sessions {
            self.host
                .runtime
                .spawn(async move { session.close().await });
        }
    }

    /// Opens a session unless one is open or opening. One bounded attempt.
    pub fn connect(&mut self, id: &str, cx: &mut Context<Self>) {
        if self
            .model
            .session(id)
            .is_some_and(|session| session.closed())
        {
            self.model.end(id);
        }
        let Some(attempt) = self.model.begin(id) else {
            return;
        };
        let backend = self.host.backend.clone();
        let target = id.to_owned();
        let engine = self.engine;
        let open = self
            .host
            .runtime
            .spawn(async move { TabularSession::open(&backend, target, engine).await });
        let id = id.to_owned();
        let settle = cx.spawn({
            let id = id.clone();
            async move |this, cx| {
                let result = match open.await {
                    Ok(Ok(session)) => Ok(session),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err("Connect task stopped".into()),
                };
                this.update(cx, |this, cx| {
                    let stale = this.model.settle(&id, attempt, result);
                    this.close(stale);
                    this.changed(cx);
                })
                .ok();
            }
        });
        self.attempts.insert(id, settle);
        self.changed(cx);
    }

    /// Ends the connection's session and hands it back for a joined close;
    /// an attempt in flight is discarded when it settles.
    pub fn disconnect(&mut self, id: &str, cx: &mut Context<Self>) -> Option<TabularSession> {
        let session = self.model.end(id);
        self.changed(cx);
        session
    }

    /// A document's request on `used` lost the transport.
    pub fn lost(&mut self, id: &str, used: &TabularSession, error: String, cx: &mut Context<Self>) {
        let session = self.model.lost(id, |session| session.same(used), error);
        if session.is_some() {
            self.close(session);
            self.changed(cx);
        }
    }
}
