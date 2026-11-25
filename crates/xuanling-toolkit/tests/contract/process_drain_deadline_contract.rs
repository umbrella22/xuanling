//! Process-area plan P1: output drains after the process tree is terminated
//! are bounded by the toolkit's process cleanup deadline.
//!
//! The toolkit terminates the child's containment unit (Unix process group)
//! on timeout, cancellation, and after the direct child exits. A descendant
//! that left the group with `setsid()` survives that kill and still holds the
//! inherited stdout/stderr pipes, so those pipes never reach EOF. Before P1 the
//! drains were joined without a deadline and the call hung forever; a later
//! cancellation could not unblock it because termination had already run.
//!
//! Contract (see `ToolkitConfig::process_cleanup_timeout`):
//! - the call returns within the cleanup deadline (default 5 s) after the tree
//!   was terminated, with its normal error code (`deadline_exceeded`,
//!   `cancelled`) or, when the direct child exited by itself, its normal result;
//! - the toolkit stops reading, closes its pipe read ends and attaches a
//!   cleanup report: `status="drain_deadline_exceeded"`, the configured
//!   `cleanup_timeout_ms`, `side_effect="unknown"` and the streams that did not
//!   reach EOF. Errors carry it in `details.cleanup`, results in `cleanup`;
//! - output captured before the deadline is returned;
//! - the escaped descendant is not killed (it is outside the containment
//!   unit), but no toolkit reader keeps its pipe open: the fixture descendant
//!   exits on its next failed write.
//!
//! Every call is wrapped in an outer timeout so a regression fails instead of
//! hanging the suite.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use xuanling_toolkit::invocation::{InvocationContext, ManualCancellation};
use xuanling_toolkit::process::{
    PipelineStage, ProcessPipelineRequest, ProcessRunRequest, ProcessStreamMode,
    SessionExecRequest, SessionOpenRequest, process_pipeline, process_run, session_exec,
    session_open,
};
use xuanling_toolkit::{FilesystemScope, PathContext, ToolErrorCode, ToolkitConfig, ToolkitState};

use crate::support::{DEFAULT_CLEANUP_TIMEOUT_MS, EscapedDescendant, assert_drain_deadline_report};

/// The cleanup deadline plus generous scheduling slack.
const OUTER: Duration = Duration::from_millis(DEFAULT_CLEANUP_TIMEOUT_MS + 7_000);
const CLEANUP: Duration = Duration::from_millis(DEFAULT_CLEANUP_TIMEOUT_MS);

fn ctx() -> InvocationContext {
    InvocationContext::new(
        PathContext::new(std::path::PathBuf::from(".")),
        FilesystemScope::Unrestricted,
        crate::support::state(),
    )
}

fn run_request(fixture: &EscapedDescendant, parent_exits: bool) -> ProcessRunRequest {
    ProcessRunRequest {
        program: "perl".to_string(),
        args: fixture.args(parent_exits),
        stdout: ProcessStreamMode::Inline,
        stderr: ProcessStreamMode::Inline,
        ..Default::default()
    }
}

#[tokio::test]
async fn timeout_returns_within_cleanup_deadline_when_setsid_descendant_holds_stdout() {
    let fixture = EscapedDescendant::new();
    let mut req = run_request(&fixture, false);
    req.timeout_ms = Some(1_000);

    let start = Instant::now();
    let err = tokio::time::timeout(OUTER + Duration::from_secs(1), process_run(&ctx(), &req))
        .await
        .expect("timeout must not hang on a pipe held by a setsid descendant")
        .expect_err("a timed-out run is an error");
    let elapsed = start.elapsed();

    assert_eq!(err.code, ToolErrorCode::DeadlineExceeded, "{err:?}");
    assert_eq!(err.details["reason"], json!("timeout"), "{err:?}");
    assert_eq!(err.details["timeout_ms"], json!(1_000), "{err:?}");
    assert_drain_deadline_report(
        &err.details["cleanup"],
        DEFAULT_CLEANUP_TIMEOUT_MS,
        "stdout",
    );
    assert!(
        elapsed >= CLEANUP,
        "drains must get the full cleanup deadline, returned after {elapsed:?}"
    );
    fixture.assert_dies_of_closed_pipe().await;
}

#[tokio::test]
async fn cancellation_returns_within_cleanup_deadline_when_setsid_descendant_holds_stdout() {
    let fixture = EscapedDescendant::new();
    let req = run_request(&fixture, false);
    let cancel = ManualCancellation::new();
    let ctx = ctx().with_cancellation(Arc::new(cancel.clone()));

    let run = process_run(&ctx, &req);
    let trigger = async {
        fixture.wait_started().await;
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(OUTER, async { tokio::join!(run, trigger) })
        .await
        .expect("cancellation must not hang on a pipe held by a setsid descendant");
    let err = result.expect_err("a cancelled run is an error");

    assert_eq!(err.code, ToolErrorCode::Cancelled, "{err:?}");
    assert_drain_deadline_report(
        &err.details["cleanup"],
        DEFAULT_CLEANUP_TIMEOUT_MS,
        "stdout",
    );
    fixture.assert_dies_of_closed_pipe().await;
}

#[cfg(feature = "tokio-util")]
#[tokio::test]
async fn token_cancellation_returns_within_cleanup_deadline_when_setsid_descendant_holds_stdout() {
    use tokio_util::sync::CancellationToken;

    let fixture = EscapedDescendant::new();
    let req = run_request(&fixture, false);
    let token = CancellationToken::new();
    let ctx = ctx().with_cancellation_token(token.clone());

    let run = process_run(&ctx, &req);
    let trigger = async {
        fixture.wait_started().await;
        token.cancel();
    };
    let (result, ()) = tokio::time::timeout(OUTER, async { tokio::join!(run, trigger) })
        .await
        .expect("token cancellation must not hang on a pipe held by a setsid descendant");
    let err = result.expect_err("a cancelled run is an error");

    assert_eq!(err.code, ToolErrorCode::Cancelled, "{err:?}");
    assert_drain_deadline_report(
        &err.details["cleanup"],
        DEFAULT_CLEANUP_TIMEOUT_MS,
        "stdout",
    );
    fixture.assert_dies_of_closed_pipe().await;
}

#[tokio::test]
async fn exited_child_returns_partial_output_and_cleanup_report_when_setsid_descendant_holds_stdout()
 {
    let fixture = EscapedDescendant::new();
    let req = run_request(&fixture, true);

    let result = tokio::time::timeout(OUTER, process_run(&ctx(), &req))
        .await
        .expect("an exited child must not hang on a pipe held by a setsid descendant")
        .expect("the direct child exited normally");

    assert!(
        result.success,
        "the exit status is still reported: {result:?}"
    );
    assert_eq!(result.exit_code, Some(0));
    assert!(
        result.stdout.as_deref().unwrap_or("").contains("before\n"),
        "output captured before the deadline is returned: {result:?}"
    );
    let value = serde_json::to_value(&result).expect("serialize result");
    assert_drain_deadline_report(&value["cleanup"], DEFAULT_CLEANUP_TIMEOUT_MS, "stdout");
    fixture.assert_dies_of_closed_pipe().await;
}

#[tokio::test]
async fn ordinary_run_reports_no_cleanup() {
    let req = ProcessRunRequest {
        program: "printf".to_string(),
        args: vec!["%s".to_string(), "done".to_string()],
        stdout: ProcessStreamMode::Inline,
        stderr: ProcessStreamMode::Inline,
        ..Default::default()
    };
    let result = process_run(&ctx(), &req).await.expect("printf runs");
    assert_eq!(result.stdout.as_deref(), Some("done"));
    let value = serde_json::to_value(&result).expect("serialize result");
    assert!(
        value.get("cleanup").is_none(),
        "a run whose drains reached EOF has no cleanup report: {value}"
    );
}

#[tokio::test]
async fn session_exec_returns_within_cleanup_deadline_when_setsid_descendant_holds_stdout() {
    let fixture = EscapedDescendant::new();
    let ctx = ctx();
    let open = session_open(
        &ctx,
        &SessionOpenRequest {
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: false,
        },
    )
    .expect("session_open");
    let req = SessionExecRequest {
        deterministic: false,
        session_id: open.session_id,
        program: "perl".to_string(),
        args: fixture.args(true),
        stdin: None,
        stdout: ProcessStreamMode::Inline,
        stderr: ProcessStreamMode::Inline,
        env: BTreeMap::new(),
        preview_max_bytes: None,
    };

    let result = tokio::time::timeout(OUTER, session_exec(&ctx, &req))
        .await
        .expect("session_exec must not hang on a pipe held by a setsid descendant")
        .expect("the direct child exited normally");

    assert!(result.success, "{result:?}");
    assert!(
        result.stdout.as_deref().unwrap_or("").contains("before\n"),
        "output captured before the deadline is returned: {result:?}"
    );
    let value = serde_json::to_value(&result).expect("serialize result");
    assert_drain_deadline_report(&value["cleanup"], DEFAULT_CLEANUP_TIMEOUT_MS, "stdout");
    fixture.assert_dies_of_closed_pipe().await;
}

#[tokio::test]
async fn pipeline_returns_within_cleanup_deadline_when_setsid_descendant_holds_stdout() {
    let fixture = EscapedDescendant::new();
    let req = ProcessPipelineRequest {
        stages: vec![PipelineStage {
            program: "perl".to_string(),
            args: fixture.args(true),
            env: BTreeMap::new(),
            remove_env: Vec::new(),
            inherit_env: false,
            cwd: None,
        }],
        stdin: None,
        stdout: ProcessStreamMode::Inline,
        preview_max_bytes: None,
        deterministic: false,
    };

    let result = tokio::time::timeout(OUTER, process_pipeline(&ctx(), &req))
        .await
        .expect("a pipeline must not hang on a pipe held by a setsid descendant")
        .expect("the stage exited normally");

    assert!(result.success, "{result:?}");
    assert!(
        result.stdout.as_deref().unwrap_or("").contains("before\n"),
        "output captured before the deadline is returned: {result:?}"
    );
    let value = serde_json::to_value(&result).expect("serialize result");
    assert_drain_deadline_report(&value["cleanup"], DEFAULT_CLEANUP_TIMEOUT_MS, "stdout");
    fixture.assert_dies_of_closed_pipe().await;
}

fn isolated_ctx(cleanup_timeout: Duration) -> (tempfile::TempDir, InvocationContext) {
    let artifacts = tempfile::tempdir().expect("artifact dir");
    let mut config = ToolkitConfig::new(artifacts.path());
    config.process_cleanup_timeout = cleanup_timeout;
    let ctx = InvocationContext::new(
        PathContext::new(std::path::PathBuf::from(".")),
        FilesystemScope::Unrestricted,
        ToolkitState::new(config),
    );
    (artifacts, ctx)
}

#[tokio::test]
async fn configured_cleanup_timeout_bounds_the_drain() {
    let fixture = EscapedDescendant::new();
    let (_artifacts, ctx) = isolated_ctx(Duration::from_millis(300));
    let req = run_request(&fixture, true);

    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(5), process_run(&ctx, &req))
        .await
        .expect("a short cleanup deadline returns quickly")
        .expect("the direct child exited normally");
    let elapsed = start.elapsed();

    let value = serde_json::to_value(&result).expect("serialize result");
    assert_drain_deadline_report(&value["cleanup"], 300, "stdout");
    assert!(
        elapsed < Duration::from_secs(3),
        "the configured deadline, not the default, applies: {elapsed:?}"
    );
    fixture.assert_dies_of_closed_pipe().await;
}

#[test]
fn zero_cleanup_timeout_is_rejected() {
    let mut config = ToolkitConfig::new(std::env::temp_dir().join("xuanling-zero-cleanup"));
    config.process_cleanup_timeout = Duration::ZERO;
    let err = config
        .validate()
        .expect_err("zero cleanup timeout is invalid");
    assert_eq!(err.code, ToolErrorCode::InvalidInput, "{err:?}");
    assert_eq!(err.details["field"], json!("process_cleanup_timeout"));
    let err = ToolkitState::try_new(config).expect_err("try_new validates");
    assert_eq!(err.code, ToolErrorCode::InvalidInput, "{err:?}");
}

#[tokio::test]
async fn large_output_that_reaches_eof_is_not_cut_off() {
    // 50 MiB through an ordinary pipe: the drain reaches EOF normally, so the
    // deadline (which only starts once the tree is terminated) never fires.
    let (_artifacts, ctx) = isolated_ctx(Duration::from_millis(DEFAULT_CLEANUP_TIMEOUT_MS));
    let size: u64 = 50 * 1024 * 1024;
    let req = ProcessRunRequest {
        program: "perl".to_string(),
        args: vec![
            "-e".to_string(),
            "my $c = 'x' x 1048576; print $c for 1..$ARGV[0];".to_string(),
            (size / 1_048_576).to_string(),
        ],
        stdout: ProcessStreamMode::Inline,
        stderr: ProcessStreamMode::Inline,
        preview_max_bytes: Some(1024),
        ..Default::default()
    };
    let result = tokio::time::timeout(Duration::from_secs(120), process_run(&ctx, &req))
        .await
        .expect("large output completes")
        .expect("perl runs");
    assert!(result.success, "{result:?}");
    assert_eq!(result.stdout_total_bytes, Some(size));
    assert_eq!(result.stdout_truncated, Some(true));
    assert!(result.cleanup.is_none(), "{:?}", result.cleanup);
}
