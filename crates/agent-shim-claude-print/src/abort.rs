//! Cooperative cancellation handle and signal backed by `tokio::sync::watch`.

use tokio::sync::watch;

/// Trigger side of an in-process cancellation token.
#[derive(Clone, Debug)]
pub struct AbortHandle {
    tx: watch::Sender<bool>,
}

/// Receiver side observed by async `claude --print` sessions.
#[derive(Clone, Debug)]
pub struct AbortSignal {
    rx: Option<watch::Receiver<bool>>,
}

impl AbortHandle {
    /// Creates a new un-aborted `(AbortHandle, AbortSignal)` pair.
    #[must_use]
    pub fn new() -> (Self, AbortSignal) {
        let (tx, rx) = watch::channel(false);
        (Self { tx }, AbortSignal { rx: Some(rx) })
    }

    /// Marks the signal as aborted and wakes all waiting receivers.
    pub fn abort(&self) {
        let _ = self.tx.send(true);
    }

    /// Creates a new [`AbortSignal`] bound to this handle.
    #[must_use]
    pub fn subscribe(&self) -> AbortSignal {
        AbortSignal {
            rx: Some(self.tx.subscribe()),
        }
    }
}

impl Default for AbortHandle {
    fn default() -> Self {
        Self::new().0
    }
}

impl AbortSignal {
    /// Returns a signal that never fires, useful for callers without external cancellation.
    #[must_use]
    pub const fn never() -> Self {
        Self { rx: None }
    }

    /// Returns `true` if [`AbortHandle::abort`] has already been called.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.rx.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// Waits until [`AbortHandle::abort`] is called.
    /// If the signal was created via [`AbortSignal::never`] or its handle was dropped without
    /// calling `abort`, this pends forever without spuriously signalling cancellation.
    pub async fn cancelled(&mut self) {
        let Some(ref mut rx) = self.rx else {
            std::future::pending::<()>().await;
            return;
        };
        if *rx.borrow_and_update() {
            return;
        }
        loop {
            match rx.changed().await {
                Ok(()) => {
                    if *rx.borrow_and_update() {
                        return;
                    }
                }
                Err(_) => {
                    std::future::pending::<()>().await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn abort_handle_wakes_signal_and_dropped_handle_does_not_abort() {
        let (handle, mut sig) = AbortHandle::new();
        let mut sig2 = handle.subscribe();
        assert!(!sig.is_aborted());
        handle.abort();
        assert!(sig.is_aborted());
        sig.cancelled().await;
        sig2.cancelled().await;

        let (dropped_handle, mut live_sig) = AbortHandle::new();
        drop(dropped_handle);
        let res = tokio::time::timeout(Duration::from_millis(20), live_sig.cancelled()).await;
        assert!(res.is_err());

        let mut never = AbortSignal::never();
        assert!(!never.is_aborted());
        let res_never = tokio::time::timeout(Duration::from_millis(20), never.cancelled()).await;
        assert!(res_never.is_err());
    }
}
