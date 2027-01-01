//! Work that many callers ask for at once and that is done once for all of them.

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;

use tokio::sync::watch;

/// A piece of work [`all_at_once`] waits for.
pub type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Waits for every piece of `work` together and answers their outcomes in the order given, so that one that is slow costs no more than itself.
pub async fn all_at_once<T>(work: Vec<Work<'_, T>>) -> Vec<T> {
    let mut work: Vec<_> = work.into_iter().map(|piece| (piece, None)).collect();
    poll_fn(|cx| {
        let mut waiting = false;
        for (piece, outcome) in &mut work {
            if outcome.is_none() {
                match piece.as_mut().poll(cx) {
                    Poll::Ready(done) => *outcome = Some(done),
                    Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    work.into_iter()
        .filter_map(|(_, outcome)| outcome)
        .collect()
}

type Running<T> = Arc<Mutex<BTreeMap<String, watch::Receiver<Option<T>>>>>;

/// One piece of work at a time under each key, whose outcome goes to every caller that asked while it ran.
///
/// The work runs on a task of its own, so it is finished whoever stops waiting for it: a login's rotated token is stored though the client whose request had it renewed has gone.
pub struct SharedWork<T>(Running<T>);

impl<T> Default for SharedWork<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

/// Takes the work's entry away when the work ends, however it ends.
struct Entry<T> {
    running: Running<T>,
    key: String,
}

impl<T> Drop for Entry<T> {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        running.remove(&self.key);
    }
}

impl<T: Clone + Send + Sync + 'static> SharedWork<T> {
    /// Waits for the work running under `key`, or returns `None` when none runs.
    ///
    /// # Panics
    ///
    /// Panics when the work did.
    pub async fn join(&self, key: &str) -> Option<T> {
        let outcome = {
            let running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            running.get(key).cloned()
        };
        match outcome {
            Some(outcome) => Some(finished(outcome).await),
            None => None,
        }
    }

    /// Waits for the work running under `key`, or for `work`, which is started when none runs.
    ///
    /// # Panics
    ///
    /// Panics when the work did.
    pub async fn run<F>(&self, key: impl Into<String>, work: impl FnOnce() -> F) -> T
    where
        F: Future<Output = T> + Send + 'static,
    {
        let key = key.into();
        let outcome = {
            let mut running = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(outcome) = running.get(&key) {
                outcome.clone()
            } else {
                let (done, outcome) = watch::channel(None);
                running.insert(key.clone(), outcome.clone());
                let entry = Entry {
                    running: Arc::clone(&self.0),
                    key,
                };
                let work = work();
                tokio::spawn(async move {
                    let finished = work.await;
                    // A caller that asks from here on wants the work done afresh.
                    drop(entry);
                    done.send_replace(Some(finished));
                });
                outcome
            }
        };
        finished(outcome).await
    }
}

async fn finished<T: Clone>(mut outcome: watch::Receiver<Option<T>>) -> T {
    let finished = outcome.wait_for(Option::is_some).await;
    finished
        .ok()
        .and_then(|finished| finished.clone())
        .expect("the shared work finishes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::sync::Semaphore;

    /// Work that ends once `gate` lets it and answers with how many times it has run.
    fn counted(
        runs: &Arc<AtomicU32>,
        gate: &Arc<Semaphore>,
    ) -> impl Future<Output = u32> + Send + use<> {
        let (runs, gate) = (Arc::clone(runs), Arc::clone(gate));
        async move {
            let run = runs.fetch_add(1, Ordering::SeqCst) + 1;
            gate.acquire().await.unwrap().forget();
            run
        }
    }

    #[tokio::test]
    async fn callers_under_one_key_share_one_run_and_the_next_caller_gets_another() {
        let (work, runs, gate) = (SharedWork::default(), Arc::default(), Semaphore::new(0));
        let gate = Arc::new(gate);
        let ask = |key: &'static str| work.run(key, || counted(&runs, &gate));
        let (first, second, other, ()) = tokio::join!(ask("a"), ask("a"), ask("b"), async {
            gate.add_permits(2);
        });
        assert_eq!(first, second);
        assert_ne!(first, other);
        gate.add_permits(1);
        assert_eq!(ask("a").await, 3);
        assert_eq!(work.join("a").await, None);
    }

    #[tokio::test]
    async fn work_is_finished_though_the_caller_that_started_it_has_gone() {
        let (work, runs) = (Arc::new(SharedWork::default()), Arc::default());
        let gate = Arc::new(Semaphore::new(0));
        let started = {
            let (work, runs, gate) = (Arc::clone(&work), Arc::clone(&runs), Arc::clone(&gate));
            tokio::spawn(async move { work.run("a", || counted(&runs, &gate)).await })
        };
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        started.abort();
        started.await.unwrap_err();
        let joins = work.run("a", || counted(&runs, &gate));
        let (joined, ()) = tokio::join!(joins, async { gate.add_permits(1) });
        assert_eq!(joined, 1);
    }

    #[tokio::test]
    async fn work_that_panics_does_not_stop_the_next() {
        let work = Arc::new(SharedWork::<u32>::default());
        let panics = Arc::clone(&work);
        let caller =
            tokio::spawn(
                async move { panics.run("a", || async { panic!("the work fails") }).await },
            );
        assert!(caller.await.unwrap_err().is_panic());
        assert_eq!(work.run("a", || async { 7 }).await, 7);
    }
}
