//! Instance-local job registry and final result contract.
//!
//! The registry is the only source of truth for a live bridge instance. It is
//! deliberately in-memory: there is no database, no event file and no restart
//! recovery. Deduplication and concurrency limits are scoped to this process.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use xuanling_toolkit::process::containment::ProcessTree;

use crate::cleanup;
use crate::collector::NativeUsage;
use crate::config::RuntimeConfig;
use crate::error::{BridgeError, ErrorCode};
use crate::session::{JobScratch, NativeSessionId};
use crate::supervisor::{cancel_error, cancel_status, publish_report};
use crate::task::{FrozenTask, SubmitInput, freeze, payload_fingerprint, timestamp};

/// Terminal statuses exposed by `harness_wait` / `harness_cancel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
    NeedsInput,
    Interrupted,
}

impl TerminalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::NeedsInput => "needs_input",
            Self::Interrupted => "interrupted",
        }
    }
}

/// A native or execution failure attached to a result.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResultError {
    pub code: String,
    pub message: String,
}

/// Process cleanup evidence captured when the result was formed.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct Cleanup {
    pub confirmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The complete answer delivered to the controller.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct FinalResult {
    pub job_id: String,
    pub instance_id: String,
    pub request_id: String,
    pub harness: String,
    pub adapter_version: String,
    pub status: TerminalStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_final_output: Option<String>,
    pub output_complete: bool,
    pub redacted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ResultError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<ResultError>,
    pub cleanup: Cleanup,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_error: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<NativeUsage>,
}

/// Why the bridge stopped the worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    User,
    Deadline,
    Shutdown,
}

/// The latest suspended turn as seen by a controller. Native identity and
/// previous turns stay inside the worker session.
#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct TurnSnapshot {
    pub turn: u32,
    #[serde(flatten)]
    pub result: TurnResult,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct TurnResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_output: Option<String>,
    pub output_complete: bool,
    pub redacted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<ResultError>,
    pub cleanup: Cleanup,
    pub started_at: String,
    pub finished_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<NativeUsage>,
}

impl From<&FinalResult> for TurnResult {
    fn from(result: &FinalResult) -> Self {
        Self {
            worker_output: result.worker_final_output.clone(),
            output_complete: result.output_complete,
            redacted: result.redacted,
            exit_code: result.exit_code,
            delivery_error: result.delivery_error.clone(),
            cleanup: result.cleanup.clone(),
            started_at: result.started_at.clone(),
            finished_at: result.finished_at.clone(),
            duration_ms: result.duration_ms,
            usage: result.usage,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WaitActivity {
    pub job_elapsed_ms: Option<u64>,
    pub last_activity_age_ms: Option<u64>,
    pub protocol_events_seen: Option<u64>,
    pub steps_completed: Option<u64>,
}

#[derive(Default)]
struct Activity {
    started: Option<Instant>,
    last_output: Option<Instant>,
    protocol_events_seen: Option<u64>,
    steps_completed: Option<u64>,
}

impl Activity {
    fn snapshot(&self) -> WaitActivity {
        let now = Instant::now();
        WaitActivity {
            job_elapsed_ms: self.started.map(|time| elapsed_ms(now, time)),
            last_activity_age_ms: self.last_output.map(|time| elapsed_ms(now, time)),
            protocol_events_seen: self.protocol_events_seen,
            steps_completed: self.steps_completed,
        }
    }
}

fn elapsed_ms(now: Instant, from: Instant) -> u64 {
    u64::try_from(now.duration_since(from).as_millis()).unwrap_or(u64::MAX)
}

/// One execution of a logical job. Each accepted turn owns its cancel token,
/// deadline, activity and containment handle.
pub struct Job {
    pub id: String,
    pub instance_id: String,
    pub request_id: String,
    pub task: FrozenTask,
    pub turn: u32,
    pub continuable: bool,
    pub(crate) resume_id: Option<NativeSessionId>,
    pub(crate) scratch: Option<Arc<JobScratch>>,
    pub cancel: CancellationToken,
    cancel_reason: Mutex<Option<CancelReason>>,
    tree: Mutex<Option<ProcessTree>>,
    pub accepted_at: OffsetDateTime,
    pub(crate) relative_deadline: Option<Instant>,
    accepted_instant: Instant,
    activity: Mutex<Activity>,
    running: AtomicBool,
}

impl Job {
    fn new(
        identity: (&str, &str, &str),
        task: FrozenTask,
        turn: u32,
        continuable: bool,
        resume_id: Option<NativeSessionId>,
        scratch: Option<Arc<JobScratch>>,
    ) -> Result<Self, BridgeError> {
        let accepted_instant = Instant::now();
        let relative_deadline = task
            .relative_timeout
            .map(|timeout| {
                accepted_instant
                    .checked_add(timeout)
                    .ok_or_else(|| BridgeError::invalid_request("deadline_ms is out of range"))
            })
            .transpose()?;
        Ok(Self {
            id: identity.0.to_owned(),
            instance_id: identity.1.to_owned(),
            request_id: identity.2.to_owned(),
            task,
            turn,
            continuable,
            resume_id,
            scratch,
            cancel: CancellationToken::new(),
            cancel_reason: Mutex::new(None),
            tree: Mutex::new(None),
            accepted_at: OffsetDateTime::now_utc(),
            relative_deadline,
            accepted_instant,
            activity: Mutex::new(Activity::default()),
            running: AtomicBool::new(false),
        })
    }

    pub(crate) fn observe_output(&self, collector: &dyn crate::collector::Collector) {
        if let Ok(mut activity) = self.activity.lock() {
            activity.last_output = Some(Instant::now());
            activity.protocol_events_seen = collector.protocol_events_seen();
            activity.steps_completed = collector.steps_completed();
        }
    }

    pub(crate) fn duration_ms(&self) -> u64 {
        let start = self
            .activity
            .lock()
            .ok()
            .and_then(|a| a.started)
            .unwrap_or(self.accepted_instant);
        elapsed_ms(Instant::now(), start)
    }

    pub fn mark_running(&self) -> bool {
        if self.running.swap(true, Ordering::AcqRel) {
            return false;
        }
        if let Ok(mut activity) = self.activity.lock() {
            activity.started = Some(Instant::now());
        }
        true
    }

    /// Record the first cancellation reason and signal this turn's supervisor.
    pub fn request_cancel(&self, reason: CancelReason) -> bool {
        let Ok(mut slot) = self.cancel_reason.lock() else {
            return false;
        };
        if slot.is_some() {
            return false;
        }
        *slot = Some(reason);
        self.cancel.cancel();
        true
    }

    pub fn reason(&self) -> Option<CancelReason> {
        self.cancel_reason.lock().ok().and_then(|slot| *slot)
    }

    pub fn attach_tree(&self, tree: ProcessTree) {
        if let Ok(mut slot) = self.tree.lock() {
            *slot = Some(tree);
        }
    }

    pub fn containment(&self) -> Option<ProcessTree> {
        self.tree.lock().ok().and_then(|slot| slot.clone())
    }
}

pub struct SubmitOutcome {
    pub job: Arc<Job>,
    pub reused: bool,
    pub turn: u32,
    pub status: &'static str,
}

impl std::fmt::Debug for SubmitOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SubmitOutcome")
            .field("job_id", &self.job.id)
            .field("reused", &self.reused)
            .field("turn", &self.turn)
            .finish()
    }
}

#[derive(Clone)]
struct Receipt {
    fingerprint: String,
    turn: u32,
}

struct InitialReceipt {
    fingerprint: String,
    job_id: String,
}

// Phase and slot accounting share the registry lock. In particular a waiter
// cannot observe Suspended before a new submit can see the returned slot.
enum Phase {
    Active,
    Suspended {
        resume_id: NativeSessionId,
        result: Box<FinalResult>,
    },
    Finalizing,
    Finished(Box<FinalResult>),
}

#[derive(Default)]
struct Totals {
    first_started_at: Option<String>,
    previous_cumulative_usage: Option<NativeUsage>,
    duration_ms: Option<u64>,
    usage: Option<NativeUsage>,
}

impl Totals {
    fn record(
        &mut self,
        result: &mut FinalResult,
        cumulative: bool,
        turn: u32,
        same_session: bool,
    ) {
        if cumulative {
            let checkpoint = self.previous_cumulative_usage;
            self.previous_cumulative_usage = result.usage;
            if turn > 1 {
                result.usage = if same_session {
                    result
                        .usage
                        .zip(checkpoint)
                        .and_then(|(next, previous)| next.checked_delta(previous))
                } else {
                    None
                };
            }
        }
        if self.first_started_at.is_none() {
            self.first_started_at = Some(result.started_at.clone());
            self.duration_ms = result.duration_ms;
            self.usage = result.usage;
        } else {
            self.duration_ms = self
                .duration_ms
                .zip(result.duration_ms)
                .and_then(|(a, b)| a.checked_add(b));
            self.usage = self
                .usage
                .zip(result.usage)
                .and_then(|(a, b)| a.checked_sum(b));
        }
    }

    fn apply(&self, result: &mut FinalResult) {
        if let Some(started) = &self.first_started_at {
            result.started_at = started.clone();
        }
        result.duration_ms = self.duration_ms;
        result.usage = self.usage;
    }
}

struct Entry {
    current: Arc<Job>,
    phase: Phase,
    holds_slot: bool,
    continuations: HashMap<String, Receipt>,
    totals: Totals,
    changes: watch::Sender<()>,
    // Tracks the process part independently during cleanup retries.
    process_confirmed: bool,
}

impl Entry {
    fn status(&self) -> &'static str {
        match &self.phase {
            Phase::Active if self.current.running.load(Ordering::Acquire) => "running",
            Phase::Active => "accepted",
            Phase::Finalizing => "running",
            Phase::Suspended { result, .. } if result.status == TerminalStatus::NeedsInput => {
                "needs_input"
            }
            Phase::Suspended { .. } => "turn_ready",
            Phase::Finished(result) => result.status.as_str(),
        }
    }

    fn receipt(&self, turn: u32, reused: bool) -> SubmitOutcome {
        SubmitOutcome {
            job: self.current.clone(),
            reused,
            turn,
            status: self.status(),
        }
    }

    fn pending(&self, started: Instant) -> WaitOutcome {
        WaitOutcome::Pending {
            status: self.status(),
            elapsed_ms: elapsed_ms(Instant::now(), started),
            activity: self
                .current
                .activity
                .lock()
                .map_or_else(|_| WaitActivity::default(), |a| a.snapshot()),
            turn: self.current.continuable.then_some(self.current.turn),
        }
    }
}

struct State {
    jobs: HashMap<String, Entry>,
    requests: HashMap<String, InitialReceipt>,
    active: usize,
    shutting_down: bool,
}

pub struct Registry {
    pub config: Arc<RuntimeConfig>,
    state: Mutex<State>,
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum WaitOutcome {
    Pending {
        status: &'static str,
        elapsed_ms: u64,
        activity: WaitActivity,
        turn: Option<u32>,
    },
    Turn {
        needs_input: bool,
        snapshot: TurnSnapshot,
    },
    Final(FinalResult),
}

pub struct ContinueInput {
    pub job_id: String,
    pub request_id: String,
    pub prompt: Option<String>,
    pub task_file: Option<String>,
    pub deadline_at: Option<String>,
    pub deadline_ms: Option<u64>,
}

impl Registry {
    pub fn new(config: Arc<RuntimeConfig>) -> Self {
        Self {
            config,
            state: Mutex::new(State {
                jobs: HashMap::new(),
                requests: HashMap::new(),
                active: 0,
                shutting_down: false,
            }),
        }
    }

    pub fn instance_id(&self) -> &str {
        &self.config.instance_id
    }

    pub fn submit(&self, input: SubmitInput) -> Result<SubmitOutcome, BridgeError> {
        self.submit_mode(input, false)
    }

    pub fn submit_mode(
        &self,
        input: SubmitInput,
        continuable: bool,
    ) -> Result<SubmitOutcome, BridgeError> {
        if input.instance_id != self.instance_id() {
            return Err(BridgeError::new(
                ErrorCode::InstanceChanged,
                "instance_id does not belong to this bridge process",
            ));
        }
        let request_id = input.request_id.clone();
        validate_request_id(&request_id)?;
        let adapter = self.config.adapter(&input.adapter);
        crate::adapters::require_submission(&input.adapter, adapter.as_deref(), continuable)?;
        let adapter =
            adapter.ok_or_else(|| BridgeError::internal("accepted adapter disappeared"))?;
        let fingerprint = format!(
            "{}:{continuable}",
            payload_fingerprint(&self.config, &input)
        );
        {
            let state = self.lock()?;
            if let Some(outcome) = Self::initial_replay(&state, &request_id, &fingerprint)? {
                return Ok(outcome);
            }
            self.check_capacity(&state, true)?;
        }
        let task = freeze(&self.config, input)?;
        let mut state = self.lock()?;
        if let Some(outcome) = Self::initial_replay(&state, &request_id, &fingerprint)? {
            return Ok(outcome);
        }
        self.check_capacity(&state, true)?;
        let id = format!("{}-job-{}", self.instance_id(), Uuid::new_v4().simple());
        let mut job = Job::new(
            (&id, self.instance_id(), &request_id),
            task,
            1,
            continuable,
            None,
            None,
        )?;
        if adapter.needs_scratch(continuable) {
            job.scratch = Some(Arc::new(JobScratch::create().map_err(|_| {
                BridgeError::new(
                    ErrorCode::SpawnFailed,
                    "cannot create private worker directory",
                )
            })?));
        }
        let job = Arc::new(job);
        let entry = Entry {
            current: job,
            phase: Phase::Active,
            holds_slot: true,
            continuations: HashMap::new(),
            totals: Totals::default(),
            changes: watch::channel(()).0,
            process_confirmed: false,
        };
        let outcome = entry.receipt(1, false);
        state.requests.insert(
            request_id,
            InitialReceipt {
                fingerprint,
                job_id: id.clone(),
            },
        );
        state.jobs.insert(id, entry);
        state.active += 1;
        Ok(outcome)
    }

    fn initial_replay(
        state: &State,
        request_id: &str,
        fingerprint: &str,
    ) -> Result<Option<SubmitOutcome>, BridgeError> {
        let Some(receipt) = state.requests.get(request_id) else {
            return Ok(None);
        };
        check_fingerprint(&receipt.fingerprint, fingerprint)?;
        let entry = state.jobs.get(&receipt.job_id).ok_or_else(|| {
            BridgeError::new(
                ErrorCode::JobContextLost,
                "request job is no longer available",
            )
        })?;
        Ok(Some(entry.receipt(1, true)))
    }

    pub fn continue_job(&self, input: ContinueInput) -> Result<SubmitOutcome, BridgeError> {
        let ContinueInput {
            job_id,
            request_id,
            prompt,
            task_file,
            deadline_at,
            deadline_ms,
        } = input;
        validate_request_id(&request_id)?;
        let (next_input, fingerprint, previous_turn) = {
            let state = self.lock()?;
            let entry = self.entry(&state, &job_id)?;
            let current = &entry.current;
            let input = SubmitInput {
                instance_id: current.instance_id.clone(),
                request_id: request_id.clone(),
                adapter: current.task.adapter.clone(),
                workspace_id: current.task.workspace_id.clone(),
                prompt,
                task_file,
                save_result: current.task.save_result,
                deadline_at,
                deadline_ms,
            };
            let fingerprint = payload_fingerprint(&self.config, &input);
            if let Some(outcome) = continuation_replay(entry, &request_id, &fingerprint)? {
                return Ok(outcome);
            }
            if !matches!(entry.phase, Phase::Suspended { .. }) {
                return Err(invalid_phase("continue requires a suspended job"));
            }
            self.check_capacity(&state, false)?;
            (input, fingerprint, current.turn)
        };
        let task = freeze(&self.config, next_input)?;

        let mut state = self.lock()?;
        let entry = self.entry(&state, &job_id)?;
        if let Some(outcome) = continuation_replay(entry, &request_id, &fingerprint)? {
            return Ok(outcome);
        }
        let Phase::Suspended { resume_id, .. } = &entry.phase else {
            return Err(invalid_phase("continue requires a suspended job"));
        };
        if entry.current.turn != previous_turn {
            return Err(invalid_phase(
                "job advanced while continuation input was being frozen",
            ));
        }
        self.check_capacity(&state, false)?;
        let turn = previous_turn.checked_add(1).ok_or_else(|| {
            BridgeError::new(ErrorCode::MemoryCapacity, "job turn counter exhausted")
        })?;
        let current = &entry.current;
        let job = Arc::new(Job::new(
            (&job_id, &current.instance_id, &current.request_id),
            task,
            turn,
            true,
            Some(resume_id.clone()),
            current.scratch.clone(),
        )?);
        let entry = state.jobs.get_mut(&job_id).expect("checked entry");
        entry.continuations.try_reserve(1).map_err(|_| {
            BridgeError::new(
                ErrorCode::MemoryCapacity,
                "continuation receipts allocation failed",
            )
        })?;
        entry
            .continuations
            .insert(request_id, Receipt { fingerprint, turn });
        entry.current = job;
        entry.phase = Phase::Active;
        entry.holds_slot = true;
        entry.process_confirmed = false;
        let outcome = entry.receipt(turn, false);
        state.active += 1;
        Ok(outcome)
    }

    fn check_capacity(&self, state: &State, new_job: bool) -> Result<(), BridgeError> {
        if state.shutting_down {
            return Err(BridgeError::new(
                ErrorCode::Interrupted,
                "bridge is shutting down",
            ));
        }
        if state.active >= self.config.max_active_jobs {
            return Err(BridgeError::new(
                ErrorCode::Busy,
                format!("instance already has {} active job(s)", state.active),
            ));
        }
        if new_job && state.jobs.len() >= self.config.max_retained_jobs {
            return Err(BridgeError::new(
                ErrorCode::MemoryCapacity,
                "instance job table is at capacity",
            ));
        }
        Ok(())
    }

    pub async fn wait(
        &self,
        job_id: &str,
        wait_ms: Option<u64>,
    ) -> Result<WaitOutcome, BridgeError> {
        let started = Instant::now();
        let mut receiver = self.entry(&*self.lock()?, job_id)?.changes.subscribe();
        let mut elapsed = false;
        loop {
            let remaining =
                wait_ms.map(|ms| Duration::from_millis(ms).saturating_sub(started.elapsed()));
            {
                let state = self.lock()?;
                let entry = self.entry(&state, job_id)?;
                match &entry.phase {
                    Phase::Finished(result) => return Ok(WaitOutcome::Final((**result).clone())),
                    Phase::Suspended { result, .. } => {
                        return Ok(WaitOutcome::Turn {
                            needs_input: result.status == TerminalStatus::NeedsInput,
                            snapshot: TurnSnapshot {
                                turn: entry.current.turn,
                                result: TurnResult::from(result.as_ref()),
                            },
                        });
                    }
                    _ if elapsed || remaining.is_some_and(|duration| duration.is_zero()) => {
                        return Ok(entry.pending(started));
                    }
                    _ => {}
                }
            }
            elapsed = match remaining {
                Some(remaining) => !matches!(
                    tokio::time::timeout(remaining, receiver.changed()).await,
                    Ok(Ok(()))
                ),
                None => receiver.changed().await.is_err(),
            };
        }
    }

    pub async fn finish(&self, job_id: &str) -> Result<FinalResult, BridgeError> {
        let claim = {
            let mut state = self.lock()?;
            let entry = self.entry_mut(&mut state, job_id)?;
            match &entry.phase {
                Phase::Finished(result)
                    if entry.current.continuable && result.status == TerminalStatus::Completed =>
                {
                    return Ok((**result).clone());
                }
                Phase::Suspended { result, .. } if result.status == TerminalStatus::Completed => {
                    let mut result = (**result).clone();
                    result.finished_at = timestamp(OffsetDateTime::now_utc());
                    entry.totals.apply(&mut result);
                    entry.phase = Phase::Finalizing;
                    Some((entry.current.clone(), result))
                }
                Phase::Finalizing => None,
                _ => return Err(invalid_phase("finish requires a turn_ready job")),
            }
        };
        if let Some((job, result)) = claim {
            return Ok(self.finalize(&job, result));
        }
        let result = self.wait_terminal(job_id, stop_timeout()).await?;
        if result.status == TerminalStatus::Completed {
            Ok(result)
        } else {
            Err(invalid_phase("job settled without a successful finish"))
        }
    }

    pub async fn cancel(&self, job_id: &str) -> Result<FinalResult, BridgeError> {
        self.request_stop(job_id, CancelReason::User)?;
        let result = self.wait_terminal(job_id, stop_timeout()).await?;
        if result.cleanup.confirmed {
            Ok(result)
        } else {
            self.retry_cleanup(job_id).await
        }
    }

    fn request_stop(&self, job_id: &str, reason: CancelReason) -> Result<(), BridgeError> {
        let claim = {
            let mut state = self.lock()?;
            let entry = self.entry_mut(&mut state, job_id)?;
            match &entry.phase {
                Phase::Active => {
                    entry.current.request_cancel(reason);
                    None
                }
                Phase::Suspended { result, .. } => {
                    let mut result = (**result).clone();
                    apply_stop(&mut result, reason);
                    result.finished_at = timestamp(OffsetDateTime::now_utc());
                    entry.totals.apply(&mut result);
                    entry.phase = Phase::Finalizing;
                    Some((entry.current.clone(), result))
                }
                _ => None,
            }
        };
        if let Some((job, result)) = claim {
            self.finalize(&job, result);
        }
        Ok(())
    }

    async fn wait_terminal(
        &self,
        job_id: &str,
        timeout: Duration,
    ) -> Result<FinalResult, BridgeError> {
        let mut watch = self.entry(&*self.lock()?, job_id)?.changes.subscribe();
        let result = tokio::time::timeout(timeout, async {
            loop {
                if let Phase::Finished(result) = &self.entry(&*self.lock()?, job_id)?.phase {
                    return Ok((**result).clone());
                }
                watch
                    .changed()
                    .await
                    .map_err(|_| BridgeError::internal("job settlement channel closed"))?;
            }
        })
        .await;
        result.map_err(|_| {
            BridgeError::new(ErrorCode::CleanupUnconfirmed, "job has not settled yet")
        })?
    }

    /// Settle a turn. A user/close cancel recorded before the state commit wins
    /// over a successful native result. Late settlements cannot release slots.
    pub(crate) fn settle(
        &self,
        job: &Job,
        mut result: FinalResult,
        native_id: Option<NativeSessionId>,
        answerable: bool,
        cumulative_usage: bool,
    ) {
        {
            let Ok(mut state) = self.lock() else {
                return;
            };
            let Ok(entry) = self.entry_mut(&mut state, &job.id) else {
                return;
            };
            if entry.current.turn != job.turn || !matches!(entry.phase, Phase::Active) {
                return;
            }
            if let Some(reason @ (CancelReason::User | CancelReason::Shutdown)) = job.reason() {
                if job.continuable {
                    apply_stop(&mut result, reason);
                } else {
                    result.status = cancel_status(Some(reason));
                    result.error = cancel_error(Some(reason));
                }
            }
            entry.totals.record(
                &mut result,
                cumulative_usage,
                job.turn,
                native_id.is_some() && native_id.as_ref() == job.resume_id.as_ref(),
            );
            let resumable_status = result.status == TerminalStatus::Completed
                || (answerable && result.status == TerminalStatus::NeedsInput);
            if job.continuable && resumable_status && result.cleanup.confirmed {
                if let Some(resume_id) = native_id
                    .filter(|id| job.resume_id.as_ref().is_none_or(|previous| previous == id))
                {
                    entry.phase = Phase::Suspended {
                        resume_id,
                        result: Box::new(result),
                    };
                    entry.holds_slot = false;
                    let changes = entry.changes.clone();
                    state.active -= 1;
                    changes.send_replace(());
                    return;
                }
                result.status = TerminalStatus::Failed;
                result.error = Some(ResultError {
                    code: ErrorCode::StreamIncomplete.as_str().to_owned(),
                    message: "worker did not establish the expected private session".to_owned(),
                });
                result.output_complete = false;
                result.worker_final_output = None;
            }
            entry.totals.apply(&mut result);
            entry.phase = Phase::Finalizing;
        }
        self.finalize(job, result);
    }

    fn finalize(&self, job: &Job, mut result: FinalResult) -> FinalResult {
        let process_confirmed = result.cleanup.confirmed;
        if process_confirmed
            && job
                .scratch
                .as_ref()
                .is_some_and(|scratch| scratch.cleanup().is_err())
        {
            result.cleanup = Cleanup {
                confirmed: false,
                detail: Some("private worker directory cleanup unconfirmed".to_string()),
            };
        }
        publish_report(job, &self.config, &mut result);
        if let Ok(mut state) = self.lock() {
            Self::store_terminal(&mut state, &job.id, result.clone(), process_confirmed);
        }
        result
    }

    fn store_terminal(
        state: &mut State,
        job_id: &str,
        result: FinalResult,
        process_confirmed: bool,
    ) {
        let entry = state
            .jobs
            .get_mut(job_id)
            .expect("terminal claim retains the job");
        entry.process_confirmed = process_confirmed;
        if result.cleanup.confirmed && entry.holds_slot {
            entry.holds_slot = false;
            state.active -= 1;
        }
        entry.phase = Phase::Finished(Box::new(result));
        entry.changes.send_replace(());
    }

    async fn retry_cleanup(&self, job_id: &str) -> Result<FinalResult, BridgeError> {
        let (job, process_confirmed) = {
            let state = self.lock()?;
            let entry = self.entry(&state, job_id)?;
            (entry.current.clone(), entry.process_confirmed)
        };
        // Recheck only. Re-signalling a process group can hit a reused PID.
        let process_confirmed = if process_confirmed {
            true
        } else {
            match job.containment() {
                Some(tree) => cleanup::confirm(&tree).await,
                None => false,
            }
        };
        let mut state = self.lock()?;
        let entry = self.entry_mut(&mut state, job_id)?;
        let Phase::Finished(result) = &entry.phase else {
            return Err(invalid_phase("job has not settled"));
        };
        if result.cleanup.confirmed {
            return Ok((**result).clone());
        }
        entry.process_confirmed |= process_confirmed;
        if !entry.process_confirmed
            || job
                .scratch
                .as_ref()
                .is_some_and(|scratch| scratch.cleanup().is_err())
        {
            return Err(BridgeError::new(
                ErrorCode::CleanupUnconfirmed,
                "worker or private directory cleanup remains unconfirmed",
            ));
        }
        let mut result = (**result).clone();
        result.cleanup = Cleanup {
            confirmed: true,
            detail: None,
        };
        Self::store_terminal(&mut state, job_id, result.clone(), true);
        Ok(result)
    }

    pub async fn shutdown(&self) {
        let ids = match self.lock() {
            Ok(mut state) => {
                state.shutting_down = true;
                state.jobs.keys().cloned().collect::<Vec<_>>()
            }
            Err(_) => return,
        };
        for id in &ids {
            let _ = self.request_stop(id, CancelReason::Shutdown);
        }
        let deadline = Instant::now() + stop_timeout();
        for id in ids {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            if let Ok(result) = self.wait_terminal(&id, remaining).await
                && !result.cleanup.confirmed
            {
                let _ = tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    self.retry_cleanup(&id),
                )
                .await;
            }
        }
    }

    pub fn active_jobs(&self) -> usize {
        self.lock().map_or(0, |state| state.active)
    }
    pub fn retained_jobs(&self) -> usize {
        self.lock().map_or(0, |state| state.jobs.len())
    }

    fn entry<'s>(&self, state: &'s State, id: &str) -> Result<&'s Entry, BridgeError> {
        state.jobs.get(id).ok_or_else(|| self.unknown_job(id))
    }

    fn entry_mut<'s>(&self, state: &'s mut State, id: &str) -> Result<&'s mut Entry, BridgeError> {
        state.jobs.get_mut(id).ok_or_else(|| self.unknown_job(id))
    }

    fn unknown_job(&self, id: &str) -> BridgeError {
        if id
            .split_once("-job-")
            .is_some_and(|(instance, _)| instance != self.instance_id())
        {
            BridgeError::new(
                ErrorCode::JobContextLost,
                "job belongs to a different bridge instance",
            )
        } else {
            BridgeError::new(ErrorCode::JobNotFound, "unknown job_id")
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, State>, BridgeError> {
        self.state
            .lock()
            .map_err(|_| BridgeError::internal("registry lock poisoned"))
    }
}

fn validate_request_id(id: &str) -> Result<(), BridgeError> {
    if id.is_empty() || id.len() > 128 {
        return Err(BridgeError::invalid_request(
            "request_id must be 1..=128 bytes",
        ));
    }
    Ok(())
}

fn check_fingerprint(expected: &str, received: &str) -> Result<(), BridgeError> {
    if expected != received {
        return Err(BridgeError::new(
            ErrorCode::RequestConflict,
            "request_id was already used with a different payload",
        ));
    }
    Ok(())
}

fn continuation_replay(
    entry: &Entry,
    id: &str,
    fingerprint: &str,
) -> Result<Option<SubmitOutcome>, BridgeError> {
    if let Some(receipt) = entry.continuations.get(id) {
        check_fingerprint(&receipt.fingerprint, fingerprint)?;
        Ok(Some(entry.receipt(receipt.turn, true)))
    } else {
        Ok(None)
    }
}

fn invalid_phase(message: &str) -> BridgeError {
    BridgeError::new(ErrorCode::InvalidJobPhase, message)
}

fn apply_stop(result: &mut FinalResult, reason: CancelReason) {
    result.status = cancel_status(Some(reason));
    result.error = cancel_error(Some(reason));
    result.worker_final_output = None;
    result.output_complete = false;
    result.delivery_error = None;
}

fn stop_timeout() -> Duration {
    cleanup::CLEANUP_TIMEOUT + cleanup::DRAIN_TIMEOUT + Duration::from_secs(3)
}
