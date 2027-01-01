//! How many check and doctor reports the door collects at once, and how long a caller waits for one.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::control_api::DoorApiError;

/// Each report reads the whole configuration and may run commands, so few run at once.
const REPORTS_AT_ONCE: usize = 2;
/// How many more may wait for their turn; one past them is refused at once.
const REPORTS_WAITING: usize = 8;
/// The longest a person or a tool waits on a report.
const REPORT_DEADLINE: Duration = Duration::from_mins(5);

/// The door's places for reports, shared by every caller of its API.
#[derive(Clone, Debug)]
pub struct ReportLimits {
    admitted: Arc<Semaphore>,
    running: Arc<Semaphore>,
}

impl Default for ReportLimits {
    fn default() -> Self {
        Self {
            admitted: Arc::new(Semaphore::new(REPORTS_AT_ONCE + REPORTS_WAITING)),
            running: Arc::new(Semaphore::new(REPORTS_AT_ONCE)),
        }
    }
}

impl ReportLimits {
    /// The report `agent-shim <command>` prints, as `collect` makes it. A report whose caller stopped waiting keeps its place until it ends, since the thread it runs on cannot be stopped.
    ///
    /// # Errors
    ///
    /// 503 when every place is taken, 504 when the report outlasts its deadline and 500 when it fails.
    pub async fn run<T: Send + 'static>(
        &self,
        command: &str,
        collect: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> Result<T, DoorApiError> {
        let admitted = Arc::clone(&self.admitted).try_acquire_owned().map_err(|_| {
            DoorApiError::service_unavailable(format!(
                "the front door is busy with other work; {command} was not started, try again shortly"
            ))
        })?;
        let ended = |error: &dyn std::fmt::Display| DoorApiError::internal_error(error.to_string());
        let running = Arc::clone(&self.running).acquire_owned().await;
        let running = running.map_err(|error| ended(&error))?;
        let report = tokio::spawn(async move {
            let report = collect.await;
            drop((running, admitted));
            report
        });
        match tokio::time::timeout(REPORT_DEADLINE, report).await {
            Ok(report) => report
                .map_err(|error| ended(&error))?
                .map_err(DoorApiError::internal_error),
            Err(_) => Err(DoorApiError::gateway_timeout(format!(
                "{command} failed: it outlasted its deadline; run `agent-shim {command}` from a shell for the detail"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http::StatusCode;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reports_take_turns_and_one_past_those_waiting_is_refused() {
        let limits = ReportLimits::default();
        let (started, finish) = (Arc::new(AtomicUsize::new(0)), Arc::new(Notify::new()));
        let asked: Vec<_> = (0..REPORTS_AT_ONCE + REPORTS_WAITING)
            .map(|_| {
                let (limits, started) = (limits.clone(), Arc::clone(&started));
                let finish = Arc::clone(&finish);
                tokio::spawn(async move {
                    let report = async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        finish.notified().await;
                        Ok(())
                    };
                    limits.run("check", report).await
                })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(started.load(Ordering::SeqCst), REPORTS_AT_ONCE);
        let refused = limits.run("check", async { Ok(()) }).await.unwrap_err();
        assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
        for report in asked {
            finish.notify_one();
            report.await.unwrap().unwrap();
        }
        limits.run("check", async { Ok(()) }).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_report_is_waited_for_until_its_deadline_and_a_failed_one_says_why() {
        let limits = ReportLimits::default();
        let late = limits.run::<()>("doctor", std::future::pending());
        let late = late.await.unwrap_err();
        assert_eq!(late.status, StatusCode::GATEWAY_TIMEOUT);
        assert!(
            late.message.contains("run `agent-shim doctor`"),
            "{}",
            late.message
        );
        let failed = limits.run::<()>("doctor", async { Err("unreadable".to_owned()) });
        let failed = failed.await.unwrap_err();
        assert_eq!(failed.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(failed.message, "unreadable");
    }
}
