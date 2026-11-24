//! W1/W3 lifecycle tests: a wait window and a dropped wait future never stop
//! the worker, explicit cancellation terminates the descendant tree and
//! confirms cleanup, an explicit deadline produces `timed_out`, repeated
//! cancels are idempotent, and normal completion releases the active slot.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use xuanling_harness_bridge::jobs::{FinalResult, Job, Registry, TerminalStatus};
use xuanling_harness_bridge::supervisor;
use xuanling_harness_bridge::task::SubmitInput;

use support::{TEST_ADAPTER, config, deadline_in, final_result, input, run_one};

const WAIT_LIMIT: Duration = Duration::from_secs(15);

#[test]
fn explicit_deadline_preserves_fractional_seconds() {
    let temp = tempfile::tempdir().expect("temp dir");
    let runtime = config(temp.path(), None, 1);
    // Windows SystemTime has 100ns resolution. These values retain their
    // entire fractional part on every supported platform.
    for nanoseconds in [100, 123_456_700, 900_000_000, 999_999_900] {
        let deadline = (time::OffsetDateTime::now_utc() + time::Duration::seconds(60))
            .replace_nanosecond(nanoseconds)
            .unwrap();
        let mut request = input(
            &runtime.instance_id,
            "fractional-deadline",
            "success",
            false,
        );
        request.deadline_at = Some(
            deadline
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap(),
        );
        let frozen = xuanling_harness_bridge::task::freeze(&runtime, request).unwrap();
        let actual = frozen
            .deadline_time()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(actual.as_nanos(), deadline.unix_timestamp_nanos() as u128);
    }
}

#[tokio::test]
async fn fractional_deadline_allows_completion_inside_the_final_second() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let deadline = (time::OffsetDateTime::now_utc() + time::Duration::seconds(2))
        .replace_nanosecond(900_000_000)
        .unwrap();
    let finish_at = deadline - time::Duration::milliseconds(600);
    let payload = scenario(serde_json::json!({
        "scenario":"success-at",
        "text": finish_at.format(&time::format_description::well_known::Rfc3339).unwrap(),
    }));
    let mut request = input(
        registry.instance_id(),
        "fractional-success",
        &payload,
        false,
    );
    request.deadline_at = Some(
        deadline
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
    );
    let result = run_one(registry, request).await;
    assert_eq!(result.status, TerminalStatus::Completed);
    assert_eq!(
        result.worker_final_output.as_deref(),
        Some("finished within explicit deadline")
    );
    assert!(result.cleanup.confirmed);
}

fn scenario(value: serde_json::Value) -> String {
    value.to_string()
}

fn silent(sleep_ms: u64, text: &str) -> String {
    scenario(serde_json::json!({
        "scenario": "silent",
        "sleep_ms": sleep_ms,
        "text": text,
    }))
}

async fn spawn_job(
    registry: &Arc<Registry>,
    request: SubmitInput,
) -> (Arc<Job>, tokio::task::JoinHandle<()>) {
    let accepted = registry.submit(request).expect("submit accepted");
    let job = accepted.job.clone();
    let adapter = registry.config.adapter(TEST_ADAPTER).expect("test adapter");
    let redactor = registry.config.redactor.clone();
    let background = registry.clone();
    let supervised = job.clone();
    let handle = tokio::spawn(async move {
        supervisor::run(background, supervised, adapter, redactor).await;
    });
    (job, handle)
}

async fn wait_final(registry: &Registry, job: &Job) -> FinalResult {
    let outcome = tokio::time::timeout(WAIT_LIMIT, registry.wait(&job.id, None))
        .await
        .expect("wait settled in time")
        .expect("job readable");
    final_result(outcome)
}

#[tokio::test]
async fn wait_window_does_not_stop_the_worker() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();

    let (job, handle) = spawn_job(
        &registry,
        input(&instance, "req-wait", &silent(500, "late answer"), false),
    )
    .await;

    let first = registry
        .wait(&job.id, Some(20))
        .await
        .expect("wait window readable");
    match first {
        xuanling_harness_bridge::jobs::WaitOutcome::Turn { .. } => {
            panic!("single-turn job suspended unexpectedly")
        }
        xuanling_harness_bridge::jobs::WaitOutcome::Pending { status, .. } => {
            assert!(
                matches!(status, "accepted" | "running"),
                "unexpected pending status: {status}"
            );
        }
        xuanling_harness_bridge::jobs::WaitOutcome::Final(_) => {
            panic!("a 20ms wait window must not see the 500ms worker finish")
        }
    }

    let result = wait_final(&registry, &job).await;
    assert_eq!(result.status, TerminalStatus::Completed);
    assert_eq!(result.worker_final_output.as_deref(), Some("late answer"));
    assert!(result.cleanup.confirmed);
    handle.await.expect("supervisor task");
}

#[tokio::test]
async fn dropped_wait_future_does_not_cancel_the_job() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();

    let (job, handle) = spawn_job(
        &registry,
        input(&instance, "req-drop", &silent(400, "still running"), false),
    )
    .await;

    // Dropping the wait future after a short timeout must only end this
    // waiter; the job and its worker keep running.
    let dropped =
        tokio::time::timeout(Duration::from_millis(20), registry.wait(&job.id, None)).await;
    assert!(
        dropped.is_err(),
        "the wait future should time out and be dropped"
    );

    let result = wait_final(&registry, &job).await;
    assert_eq!(result.status, TerminalStatus::Completed);
    assert_eq!(result.worker_final_output.as_deref(), Some("still running"));
    handle.await.expect("supervisor task");
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for the process' existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(unix)]
fn process_gone(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for the process' existence.
    unsafe {
        libc::kill(pid, 0) == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
}

async fn wait_for_pid(path: &Path) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker never wrote the descendant pid file"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
async fn wait_for_exit(pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if process_gone(pid) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "descendant {pid} is still alive after cleanup was confirmed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn cancel_terminates_descendants_and_confirms_cleanup() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();
    let pid_file = temp.path().join("descendant.pid");
    let pid_file_text = pid_file.to_str().expect("utf-8 temp path").to_string();

    let (job, handle) = spawn_job(
        &registry,
        input(
            &instance,
            "req-descendants",
            &scenario(serde_json::json!({
                "scenario": "spawn-child-silent",
                "pid_file": pid_file_text,
                "text": "never",
            })),
            false,
        ),
    )
    .await;

    let pid = wait_for_pid(&pid_file).await;
    #[cfg(unix)]
    assert!(
        process_alive(pid),
        "the descendant should be running before the cancel"
    );

    let result = tokio::time::timeout(WAIT_LIMIT, registry.cancel(&job.id))
        .await
        .expect("cancel settled in time")
        .expect("cancel succeeded");
    assert_eq!(result.status, TerminalStatus::Cancelled);
    assert!(
        result.cleanup.confirmed,
        "cleanup must be confirmed after a job cancel: {:?}",
        result.cleanup
    );
    assert!(
        result.error.is_none(),
        "an explicit cancel is not a failure"
    );

    #[cfg(unix)]
    wait_for_exit(pid).await;
    #[cfg(not(unix))]
    let _ = pid;

    handle.await.expect("supervisor task");
}

#[tokio::test]
async fn repeated_cancel_is_idempotent() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();

    let (job, handle) = spawn_job(
        &registry,
        input(
            &instance,
            "req-cancel-twice",
            &silent(5_000, "never"),
            false,
        ),
    )
    .await;
    // Let the supervisor start the worker so the cancel path is exercised.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let first = tokio::time::timeout(WAIT_LIMIT, registry.cancel(&job.id))
        .await
        .expect("first cancel settled")
        .expect("first cancel succeeded");
    assert_eq!(first.status, TerminalStatus::Cancelled);
    assert!(first.cleanup.confirmed);

    let second = tokio::time::timeout(WAIT_LIMIT, registry.cancel(&job.id))
        .await
        .expect("second cancel settled")
        .expect("second cancel succeeded");
    assert_eq!(second.job_id, first.job_id);
    assert_eq!(second.status, first.status);
    assert_eq!(second.finished_at, first.finished_at);
    assert_eq!(second.cleanup.confirmed, first.cleanup.confirmed);

    handle.await.expect("supervisor task");
}

#[tokio::test]
async fn explicit_deadline_times_out() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();

    let mut request = input(&instance, "req-deadline", &silent(60_000, "never"), false);
    request.deadline_at = Some(deadline_in(1));

    let (job, handle) = spawn_job(&registry, request).await;
    let result = wait_final(&registry, &job).await;

    assert_eq!(result.status, TerminalStatus::TimedOut);
    let error = result.error.as_ref().expect("timed_out carries an error");
    assert_eq!(error.code, "DEADLINE_EXCEEDED");
    assert!(
        result.cleanup.confirmed,
        "deadline cleanup must be confirmed"
    );
    assert!(
        result.worker_final_output.is_none(),
        "the worker was stopped before producing a final answer"
    );
    handle.await.expect("supervisor task");
}

#[tokio::test]
async fn normal_completion_releases_the_active_slot() {
    let temp = tempfile::tempdir().expect("temp dir");
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let instance = registry.instance_id().to_string();

    let payload = scenario(serde_json::json!({"scenario": "success", "text": "done"}));
    let result = run_one(
        registry.clone(),
        input(&instance, "req-release-1", &payload, false),
    )
    .await;
    assert_eq!(result.status, TerminalStatus::Completed);
    assert!(result.cleanup.confirmed);
    assert_eq!(
        registry.active_jobs(),
        0,
        "normal completion releases the slot"
    );
    assert_eq!(registry.retained_jobs(), 1);

    let next = registry
        .submit(input(&instance, "req-release-2", "OK", false))
        .expect("the freed slot accepts a new job");
    assert!(!next.reused);
    assert_eq!(registry.active_jobs(), 1);
}

#[tokio::test]
async fn relative_deadline_is_explicit_and_retries_do_not_reset_it() {
    use xuanling_harness_bridge::error::ErrorCode;

    let temp = tempfile::tempdir().unwrap();
    let registry = Arc::new(Registry::new(Arc::new(config(temp.path(), None, 1))));
    let mut request = input(
        registry.instance_id(),
        "relative",
        &silent(60000, "late"),
        false,
    );
    request.deadline_ms = Some(0);
    assert_eq!(
        registry.submit(request.clone()).err().unwrap().code,
        ErrorCode::InvalidRequest
    );
    request.deadline_ms = Some(100);
    request.deadline_at = Some(deadline_in(30));
    assert_eq!(
        registry.submit(request.clone()).err().unwrap().code,
        ErrorCode::InvalidRequest
    );
    request.deadline_at = None;
    let result = run_one(registry.clone(), request.clone()).await;
    assert_eq!(result.status, TerminalStatus::TimedOut);
    assert!(result.cleanup.confirmed);
    let retry = registry.submit(request.clone()).unwrap();
    assert!(retry.reused);
    assert_eq!(retry.job.id, result.job_id);
    request.deadline_ms = Some(200);
    assert_eq!(
        registry.submit(request).err().unwrap().code,
        ErrorCode::RequestConflict
    );
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod topology_a {
    use super::*;
    use serde_json::json;
    use xuanling_harness_bridge::config::RuntimeConfig;
    use xuanling_harness_bridge::error::ErrorCode;
    use xuanling_harness_bridge::jobs::{ContinueInput, WaitOutcome};

    fn runtime(root: &Path) -> Arc<Registry> {
        let config = serde_json::from_value(json!({
            "workspaces": {"test": root},
            "results_dir": root,
            "max_active_jobs": 1,
            "workers": {"worker": {"kind":"codex", "program":support::fake_worker(),
                "version":"0.171.0", "ignore_user_config":true}}
        }))
        .unwrap();
        Arc::new(Registry::new(Arc::new(
            RuntimeConfig::from_config(config).unwrap(),
        )))
    }

    fn spawn(registry: Arc<Registry>, job: Arc<Job>) -> tokio::task::JoinHandle<()> {
        let adapter = registry.config.adapter("worker").unwrap();
        let redactor = registry.config.redactor.clone();
        tokio::spawn(supervisor::run(registry, job, adapter, redactor))
    }

    async fn suspend(registry: &Arc<Registry>, root: &Path) -> (Arc<Job>, std::path::PathBuf) {
        let marker = root.join("scratch-marker");
        let accepted = registry
            .submit_mode(
                SubmitInput {
                    instance_id: registry.instance_id().to_owned(),
                    request_id: "initial".to_owned(),
                    adapter: "worker".to_owned(),
                    workspace_id: "test".to_owned(),
                    prompt: Some(
                        json!({"scenario":"session","scratch_marker":marker,"text":"FIRST"})
                            .to_string(),
                    ),
                    task_file: None,
                    save_result: true,
                    deadline_at: None,
                    deadline_ms: None,
                },
                true,
            )
            .unwrap();
        let job = accepted.job;
        spawn(registry.clone(), job.clone()).await.unwrap();
        assert!(matches!(
            registry.wait(&job.id, Some(0)).await.unwrap(),
            WaitOutcome::Turn {
                needs_input: false,
                ..
            }
        ));
        assert_eq!(registry.active_jobs(), 0);
        let scratch = std::path::PathBuf::from(std::fs::read_to_string(marker).unwrap());
        assert!(scratch.is_dir());
        (job, scratch)
    }

    fn followup(id: &str, text: &str) -> ContinueInput {
        ContinueInput {
            job_id: id.to_owned(),
            request_id: "follow-up".to_owned(),
            prompt: Some(json!({"scenario":"session","text":text}).to_string()),
            task_file: None,
            deadline_at: None,
            deadline_ms: None,
        }
    }

    #[tokio::test]
    async fn topology_a_invalid_followup_deadline_keeps_turn_resumable() {
        let root = tempfile::tempdir().unwrap();
        let registry = runtime(root.path());
        let (job, scratch) = suspend(&registry, root.path()).await;
        let resume_marker = root.path().join("resume-marker");
        let mut next = followup(&job.id, "SECOND");
        next.prompt = Some(
            json!({"scenario":"session","scratch_marker":resume_marker,"text":"SECOND"})
                .to_string(),
        );
        next.deadline_at = Some("2000-01-01T00:00:00Z".to_owned());
        assert_eq!(
            registry.continue_job(next).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert!(!resume_marker.exists());
        assert!(scratch.exists());
        assert_eq!(registry.active_jobs(), 0);
        assert!(matches!(
            registry.wait(&job.id, Some(0)).await.unwrap(),
            WaitOutcome::Turn { .. }
        ));

        let next = registry.continue_job(followup(&job.id, "SECOND")).unwrap();
        assert_eq!(next.turn, 2);
        assert!(!next.reused);
        assert_eq!(registry.active_jobs(), 1);
        spawn(registry.clone(), next.job).await.unwrap();
        let result = registry.finish(&job.id).await.unwrap();
        assert_eq!(result.status, TerminalStatus::Completed);
        assert_eq!(result.worker_final_output.as_deref(), Some("SECOND"));
        assert!(result.cleanup.confirmed);
        assert!(!scratch.exists());
        assert_eq!(registry.active_jobs(), 0);
    }

    #[tokio::test]
    async fn busy_preserves_suspension_and_does_not_consume_request_id() {
        let root = tempfile::tempdir().unwrap();
        let registry = runtime(root.path());
        let (job, scratch) = suspend(&registry, root.path()).await;
        let active = registry
            .submit(SubmitInput {
                instance_id: registry.instance_id().to_owned(),
                request_id: "review".to_owned(),
                adapter: "worker".to_owned(),
                workspace_id: "test".to_owned(),
                prompt: Some("success".to_owned()),
                task_file: None,
                save_result: false,
                deadline_at: None,
                deadline_ms: None,
            })
            .unwrap();
        assert_eq!(
            registry
                .continue_job(followup(&job.id, "SECOND"))
                .unwrap_err()
                .code,
            ErrorCode::Busy
        );
        assert!(matches!(
            registry.wait(&job.id, Some(0)).await.unwrap(),
            WaitOutcome::Turn { .. }
        ));
        spawn(registry.clone(), active.job).await.unwrap();
        let accepted = registry.continue_job(followup(&job.id, "SECOND")).unwrap();
        assert_eq!(accepted.turn, 2);
        assert!(!accepted.reused);
        assert_eq!(
            registry.finish(&job.id).await.unwrap_err().code,
            ErrorCode::InvalidJobPhase
        );
        let replay = registry.continue_job(followup(&job.id, "SECOND")).unwrap();
        assert!(replay.reused);
        assert_eq!(replay.turn, 2);
        assert_eq!(
            registry
                .continue_job(followup(&job.id, "DIFFERENT"))
                .unwrap_err()
                .code,
            ErrorCode::RequestConflict
        );
        spawn(registry.clone(), accepted.job).await.unwrap();
        let result = registry.finish(&job.id).await.unwrap();
        assert_eq!(result.status, TerminalStatus::Completed);
        assert_eq!(result.usage.unwrap().input_tokens, Some(24));
        assert!(!scratch.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_finish_continue_and_cancel_settle_once() {
        let root = tempfile::tempdir().unwrap();
        let registry = runtime(root.path());
        let (job, scratch) = suspend(&registry, root.path()).await;
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let finish = tokio::spawn({
            let (registry, barrier, id) = (registry.clone(), barrier.clone(), job.id.clone());
            async move {
                barrier.wait().await;
                registry.finish(&id).await
            }
        });
        let resume = tokio::spawn({
            let (registry, barrier, id) = (registry.clone(), barrier.clone(), job.id.clone());
            async move {
                barrier.wait().await;
                registry.continue_job(followup(&id, "SECOND"))
            }
        });
        let cancel = tokio::spawn({
            let (registry, barrier, id) = (registry.clone(), barrier.clone(), job.id.clone());
            async move {
                barrier.wait().await;
                registry.cancel(&id).await
            }
        });
        let resumed = resume.await.unwrap();
        let finished = finish.await.unwrap();
        if let Ok(accepted) = &resumed {
            // Race the transitions, then let the accepted turn settle only
            // after the cancel request has reached it.
            tokio::time::timeout(WAIT_LIMIT, accepted.job.cancel.cancelled())
                .await
                .unwrap();
            spawn(registry.clone(), accepted.job.clone()).await.unwrap();
        }
        let cancelled = cancel.await.unwrap().unwrap();
        if resumed.is_ok() {
            assert_eq!(cancelled.status, TerminalStatus::Cancelled);
            assert_eq!(finished.unwrap_err().code, ErrorCode::InvalidJobPhase);
        } else {
            assert_eq!(resumed.unwrap_err().code, ErrorCode::InvalidJobPhase);
            if let Ok(finished) = finished {
                assert_eq!(cancelled.status, TerminalStatus::Completed);
                assert_eq!(finished.report_path, cancelled.report_path);
            } else {
                assert_eq!(cancelled.status, TerminalStatus::Cancelled);
            }
        }
        assert!(cancelled.cleanup.confirmed);
        assert!(!scratch.exists());
        assert_eq!(registry.active_jobs(), 0);
        assert_eq!(
            std::fs::read_dir(root.path())
                .unwrap()
                .filter(|e| e
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|ext| ext == "md"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn suspended_shutdown_cleans_and_restart_reports_context_loss() {
        let root = tempfile::tempdir().unwrap();
        let registry = runtime(root.path());
        let (job, scratch) = suspend(&registry, root.path()).await;
        registry.shutdown().await;
        assert!(!scratch.exists());
        let terminal = final_result(registry.wait(&job.id, Some(0)).await.unwrap());
        assert_eq!(terminal.status, TerminalStatus::Interrupted);
        assert!(terminal.cleanup.confirmed);
        assert_eq!(
            runtime(root.path())
                .wait(&job.id, Some(0))
                .await
                .unwrap_err()
                .code,
            ErrorCode::JobContextLost
        );
    }
}
