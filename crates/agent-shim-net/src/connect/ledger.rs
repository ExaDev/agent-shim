//! Which connections the CONNECT surface has open, and what ends each of them.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{Notify, oneshot};

use super::ConnectLimits;

/// Resolves when its connection is to end.
pub(super) type Cancelled = oneshot::Receiver<()>;

/// A CONNECT whose capability was accepted.
struct Authenticated {
    blind: bool,
    capability: String,
    cancel: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct LedgerState {
    next_id: u64,
    live: usize,
    pending: VecDeque<(u64, oneshot::Sender<()>)>,
    authenticated: HashMap<u64, Authenticated>,
    redirected: HashMap<u64, oneshot::Sender<()>>,
    retiring: bool,
    closed: bool,
}

impl LedgerState {
    /// Ends the authenticated connections `ends` picks.
    fn end_authenticated(&mut self, ends: impl Fn(&Authenticated) -> bool) {
        for connection in self.authenticated.values_mut() {
            if ends(connection)
                && let Some(cancel) = connection.cancel.take()
            {
                let _ = cancel.send(());
            }
        }
    }

    fn end_redirected(&mut self) {
        for (_, cancel) in self.redirected.drain() {
            let _ = cancel.send(());
        }
    }
}

pub(super) struct ConnectionLedger {
    limits: ConnectLimits,
    state: Mutex<LedgerState>,
    all_closed: Notify,
}

impl ConnectionLedger {
    pub(super) fn new(limits: ConnectLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(LedgerState::default()),
            all_closed: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, LedgerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn accept(self: &Arc<Self>, state: &mut LedgerState) -> Connection {
        state.next_id += 1;
        state.live += 1;
        Connection {
            ledger: Arc::clone(self),
            id: state.next_id,
        }
    }

    /// Takes in a connection that has yet to send its head, ending the one that has waited longest when as many as allowed already wait.
    pub(super) fn accept_pending(self: &Arc<Self>) -> (Connection, Cancelled) {
        let (cancel, cancelled) = oneshot::channel();
        let mut state = self.state();
        let connection = self.accept(&mut state);
        if state.pending.len() >= self.limits.max_pending_heads
            && let Some((_, oldest)) = state.pending.pop_front()
        {
            let _ = oldest.send(());
        }
        state.pending.push_back((connection.id, cancel));
        (connection, cancelled)
    }

    /// Takes in a connection that came without a CONNECT.
    pub(super) fn accept_redirected(self: &Arc<Self>) -> (Connection, Cancelled) {
        let (cancel, cancelled) = oneshot::channel();
        let mut state = self.state();
        let connection = self.accept(&mut state);
        state.redirected.insert(connection.id, cancel);
        (connection, cancelled)
    }

    /// The connections open under a launch's capability.
    pub(super) fn open_tunnels(&self) -> usize {
        self.state().authenticated.len()
    }

    pub(super) fn is_retiring(&self) -> bool {
        self.state().retiring
    }

    /// Ends the connections of every launch `ended` says is over.
    pub(super) fn end_launches(&self, ended: &dyn Fn(&str) -> bool) {
        self.state()
            .end_authenticated(|connection| ended(&connection.capability));
    }

    /// Ends every connection whose serving was decided, leaving those that have yet to send their heads.
    pub(super) fn end_decided(&self) {
        let mut state = self.state();
        state.end_authenticated(|_| true);
        state.end_redirected();
    }

    /// Ends every session this surface terminates, and leaves the blind tunnels to end by themselves.
    pub(super) fn retire(&self) {
        let mut state = self.state();
        state.retiring = true;
        state.end_authenticated(|connection| !connection.blind);
        state.end_redirected();
    }

    /// Ends every connection, and refuses those still being decided.
    pub(super) fn close(&self) {
        let mut state = self.state();
        state.retiring = true;
        state.closed = true;
        state.end_authenticated(|_| true);
        state.end_redirected();
        for (_, cancel) in state.pending.drain(..) {
            let _ = cancel.send(());
        }
    }

    pub(super) async fn wait_all_closed(&self) {
        loop {
            let notified = self.all_closed.notified();
            if self.state().live == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// A connection's place in the ledger, given up when it is dropped, however the task serving it ends.
pub(super) struct Connection {
    ledger: Arc<ConnectionLedger>,
    id: u64,
}

impl Connection {
    pub(super) fn head_received(&self) {
        let mut state = self.ledger.state();
        state.pending.retain(|(id, _)| *id != self.id);
    }

    /// Counts the connection as its launch's, or returns `None` when no more may be open.
    pub(super) fn establish(&self, capability: &str, blind: bool) -> Option<Cancelled> {
        let mut state = self.ledger.state();
        if state.closed || state.authenticated.len() >= self.ledger.limits.max_tunnels {
            return None;
        }
        let (cancel, cancelled) = oneshot::channel();
        let authenticated = Authenticated {
            blind,
            capability: capability.to_owned(),
            cancel: Some(cancel),
        };
        state.authenticated.insert(self.id, authenticated);
        Some(cancelled)
    }

    /// Counts a redirected connection as served on a decision made just now, so that the change of mint it was decided after does not end it, or returns `None` when the surface is draining.
    pub(super) fn decided(&self) -> Option<Cancelled> {
        let mut state = self.ledger.state();
        if state.retiring {
            return None;
        }
        let (cancel, cancelled) = oneshot::channel();
        state.redirected.insert(self.id, cancel);
        Some(cancelled)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut state = self.ledger.state();
        state.pending.retain(|(id, _)| *id != self.id);
        state.authenticated.remove(&self.id);
        state.redirected.remove(&self.id);
        state.live -= 1;
        if state.live == 0 {
            self.ledger.all_closed.notify_waiters();
        }
    }
}
