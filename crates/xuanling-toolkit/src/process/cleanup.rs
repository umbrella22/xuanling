//! Bounded settlement of a process call's I/O tasks (process-area plan P1).
//!
//! After a process call terminated its containment unit (timeout,
//! cancellation, or the direct child exiting), its stdin writer, inter-stage
//! pipe copies and output drains are joined under one cleanup deadline
//! ([`crate::ToolkitConfig::process_cleanup_timeout`]). A descendant that left
//! the containment unit (for example with `setsid()`) can hold an inherited
//! pipe open forever; without a deadline the call would never return and a
//! later cancellation could not unblock it, because termination already ran.
//!
//! At the deadline auxiliary tasks are aborted and drains are told to stop:
//! each drain returns what it captured so far and drops its read end, so no
//! toolkit reader keeps the escaped descendant's pipe open. The call then
//! reports a [`ProcessCleanupReport`] next to its normal outcome.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::time::Instant;

use crate::error::ToolError;
use crate::process::tree::AbortOnDrop;

/// What happened during cleanup. Only abnormal cleanups are reported.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", schemars(rename_all = "snake_case"))]
pub enum ProcessCleanupStatus {
    /// At least one output stream did not reach EOF before the cleanup
    /// deadline; its drain was stopped and the captured prefix returned.
    DrainDeadlineExceeded,
}

/// Whether the call may have side effects the caller cannot observe.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schemars", schemars(rename_all = "snake_case"))]
pub enum ProcessSideEffect {
    /// A process outside the containment unit may still be running.
    Unknown,
}

/// Attached to a process result (`cleanup`) or error (`details.cleanup`) when
/// cleanup did not complete normally.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ProcessCleanupReport {
    pub status: ProcessCleanupStatus,
    /// The configured cleanup deadline that expired.
    pub cleanup_timeout_ms: u64,
    pub side_effect: ProcessSideEffect,
    /// Streams that were still open at the deadline: `stdout`, `stderr`, or
    /// `stages[i].stderr` for a pipeline stage.
    pub incomplete_streams: Vec<String>,
}

/// Owner side of the drain stop signal.
pub(super) struct DrainStopper(watch::Sender<bool>);

impl DrainStopper {
    fn stop(&self) {
        self.0.send_replace(true);
    }
}

/// Drain side of the stop signal. Cloned into every drain of one call.
#[derive(Clone)]
pub(super) struct DrainStop(watch::Receiver<bool>);

impl DrainStop {
    /// Resolves once the owner asked the drain to stop.
    pub(super) async fn stopped(&mut self) {
        if self.0.wait_for(|stop| *stop).await.is_err() {
            // The owner is gone, so the call itself was dropped and the drain
            // task is being aborted; never report a stop from that.
            std::future::pending::<()>().await;
        }
    }
}

pub(super) fn drain_stop() -> (DrainStopper, DrainStop) {
    let (tx, rx) = watch::channel(false);
    (DrainStopper(tx), DrainStop(rx))
}

/// One cleanup deadline, started once the containment unit was terminated.
pub(super) struct CleanupDeadline {
    at: Instant,
    timeout: Duration,
}

impl CleanupDeadline {
    pub(super) fn start(timeout: Duration) -> Self {
        let now = Instant::now();
        // A timeout too large for the clock means "practically unbounded".
        let at = now
            .checked_add(timeout)
            .unwrap_or_else(|| now + Duration::from_secs(365 * 24 * 60 * 60));
        Self { at, timeout }
    }

    /// Settle an auxiliary task (stdin writer, pipe copy); abort it at the
    /// deadline so it releases its pipe ends.
    pub(super) async fn settle_aux(&self, mut task: AbortOnDrop<()>) {
        if tokio::time::timeout_at(self.at, task.join_ref())
            .await
            .is_err()
        {
            task.abort();
            let _ = task.join().await;
        }
    }

    /// Join drains until the deadline; then stop the remaining ones so they
    /// return their captured prefix and close their read ends. Results keep
    /// the order of `tasks`; the second vector flags drains that had not
    /// finished by the deadline.
    pub(super) async fn join_drains<T>(
        &self,
        stopper: &DrainStopper,
        mut tasks: Vec<AbortOnDrop<T>>,
    ) -> (Vec<Result<T, JoinError>>, Vec<bool>) {
        let mut results: Vec<Option<Result<T, JoinError>>> = Vec::with_capacity(tasks.len());
        let mut expired = false;
        for task in &mut tasks {
            if expired {
                results.push(None);
                continue;
            }
            match tokio::time::timeout_at(self.at, task.join_ref()).await {
                Ok(result) => results.push(Some(result)),
                Err(_) => {
                    expired = true;
                    results.push(None);
                }
            }
        }
        let incomplete: Vec<bool> = results.iter().map(Option::is_none).collect();
        if expired {
            stopper.stop();
            for (task, slot) in tasks.iter_mut().zip(results.iter_mut()) {
                if slot.is_none() {
                    // A stopped drain returns at its next await point.
                    *slot = Some(task.join_ref().await);
                }
            }
        }
        let results = results
            .into_iter()
            .map(|result| result.expect("every drain settled"))
            .collect();
        (results, incomplete)
    }

    /// The report for `incomplete` streams, or `None` when every stream
    /// reached EOF.
    pub(super) fn report(&self, incomplete: Vec<String>) -> Option<ProcessCleanupReport> {
        (!incomplete.is_empty()).then(|| ProcessCleanupReport {
            status: ProcessCleanupStatus::DrainDeadlineExceeded,
            cleanup_timeout_ms: u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
            side_effect: ProcessSideEffect::Unknown,
            incomplete_streams: incomplete,
        })
    }
}

/// Outcome of [`settle_io`]: drain results in input order plus the report.
pub(super) struct SettledIo<T> {
    pub(super) drains: Vec<Result<T, JoinError>>,
    pub(super) report: Option<ProcessCleanupReport>,
}

/// Settle a call's I/O tasks under one cleanup deadline that starts now.
/// Call it only after the containment unit was terminated. `aux` tasks
/// (stdin writers, pipe copies) are aborted at the deadline; `drains` are
/// stopped at the deadline and reported by their label.
pub(super) async fn settle_io<T>(
    timeout: Duration,
    stopper: &DrainStopper,
    aux: Vec<AbortOnDrop<()>>,
    drains: Vec<(String, AbortOnDrop<T>)>,
) -> SettledIo<T> {
    let deadline = CleanupDeadline::start(timeout);
    for task in aux {
        deadline.settle_aux(task).await;
    }
    let (labels, tasks): (Vec<String>, Vec<AbortOnDrop<T>>) = drains.into_iter().unzip();
    let (drains, incomplete) = deadline.join_drains(stopper, tasks).await;
    let incomplete = labels
        .into_iter()
        .zip(incomplete)
        .filter_map(|(label, incomplete)| incomplete.then_some(label))
        .collect();
    SettledIo {
        drains,
        report: deadline.report(incomplete),
    }
}

/// Attach a cleanup report to an error as `details.cleanup`.
pub(super) fn attach_cleanup(
    mut error: ToolError,
    report: Option<ProcessCleanupReport>,
) -> ToolError {
    let Some(report) = report else {
        return error;
    };
    let report = serde_json::to_value(report).expect("cleanup report serializes");
    match &mut error.details {
        serde_json::Value::Object(map) => {
            map.insert("cleanup".to_string(), report);
        }
        serde_json::Value::Null => {
            error.details = serde_json::json!({ "cleanup": report });
        }
        other => {
            let previous = other.take();
            error.details = serde_json::json!({ "detail": previous, "cleanup": report });
        }
    }
    error
}
