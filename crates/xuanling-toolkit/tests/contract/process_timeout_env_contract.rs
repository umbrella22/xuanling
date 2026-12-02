//! 0.12.0: `process_run` server-side timeout and the `env_seed` option.

#[cfg(unix)]
use std::collections::BTreeMap;
use std::path::PathBuf;
#[cfg(unix)]
use std::time::{Duration, Instant};

use xuanling_toolkit::process::{EnvSeed, ProcessRunRequest, ProcessStreamMode, process_run};
use xuanling_toolkit::{InvocationContext, PathContext, ToolErrorCode};

fn ctx() -> InvocationContext {
    InvocationContext::new(
        PathContext::new(PathBuf::from(".")),
        xuanling_toolkit::FilesystemScope::Unrestricted,
        crate::support::state(),
    )
}

fn request(program: &str, args: &[&str]) -> ProcessRunRequest {
    ProcessRunRequest {
        program: program.to_string(),
        args: args.iter().map(|a| a.to_string()).collect(),
        stdout: ProcessStreamMode::Inline,
        stderr: ProcessStreamMode::Inline,
        ..Default::default()
    }
}

#[tokio::test]
async fn zero_timeout_is_invalid_input() {
    let mut req = request("true", &[]);
    req.timeout_ms = Some(0);
    let err = process_run(&ctx(), &req).await.expect_err("0 is rejected");
    assert_eq!(err.code, ToolErrorCode::InvalidInput);
    assert_eq!(err.details["reason"], "invalid_timeout");
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_terminates_the_child_and_reports_deadline_exceeded() {
    let mut req = request("sleep", &["30"]);
    req.timeout_ms = Some(200);
    let start = Instant::now();
    let err = process_run(&ctx(), &req).await.expect_err("timeout fires");
    assert_eq!(err.code, ToolErrorCode::DeadlineExceeded);
    assert_eq!(err.details["reason"], "timeout");
    assert_eq!(err.details["timeout_ms"], 200);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "timeout must stop the child promptly, took {:?}",
        start.elapsed()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn timeout_also_terminates_background_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("survived");
    let script = format!("(sleep 1; touch '{}') & wait", marker.display());
    let mut req = request("sh", &["-c", &script]);
    req.timeout_ms = Some(200);
    let err = process_run(&ctx(), &req).await.expect_err("timeout fires");
    assert_eq!(err.code, ToolErrorCode::DeadlineExceeded);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!marker.exists(), "a descendant outlived the timeout");
}

#[cfg(unix)]
#[tokio::test]
async fn a_generous_timeout_does_not_change_a_normal_run() {
    let mut req = request("printf", &["%s", "ok"]);
    req.timeout_ms = Some(30_000);
    let res = process_run(&ctx(), &req).await.expect("runs");
    assert!(res.success);
    assert_eq!(res.stdout.as_deref(), Some("ok"));
}

#[cfg(unix)]
#[tokio::test]
async fn empty_seed_passes_exactly_the_explicit_map() {
    let mut req = request("/usr/bin/env", &[]);
    req.env_seed = Some(EnvSeed::Empty);
    req.env = BTreeMap::from([("ONLY_THIS".to_string(), "1".to_string())]);
    let res = process_run(&ctx(), &req).await.expect("env runs");
    assert!(res.success, "{res:?}");
    assert_eq!(res.stdout.as_deref(), Some("ONLY_THIS=1\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn minimal_seed_is_still_the_default() {
    if std::env::var_os("PATH").is_none() {
        return;
    }
    let res = process_run(&ctx(), &request("/usr/bin/env", &[]))
        .await
        .expect("env runs");
    let out = res.stdout.unwrap_or_default();
    assert!(out.lines().any(|l| l.starts_with("PATH=")), "{out}");
}

#[tokio::test]
async fn inherit_env_with_a_non_inherit_seed_is_a_conflict() {
    let mut req = request("true", &[]);
    req.inherit_env = true;
    req.env_seed = Some(EnvSeed::Empty);
    let err = process_run(&ctx(), &req).await.expect_err("conflict");
    assert_eq!(err.code, ToolErrorCode::InvalidInput);
    assert_eq!(err.details["reason"], "env_seed_conflict");
}

/// Cancellation through the invocation context (not by dropping the future)
/// must terminate the whole process tree, like the server-side timeout.
#[cfg(unix)]
#[tokio::test]
async fn context_cancellation_terminates_background_descendants() {
    use std::sync::Arc;
    use xuanling_toolkit::invocation::ManualCancellation;

    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("survived");
    let script = format!("(sleep 1; touch '{}') & wait", marker.display());
    let cancel = ManualCancellation::new();
    let ctx = ctx().with_cancellation(Arc::new(cancel.clone()));
    let canceller = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        canceller.cancel();
    });
    let start = Instant::now();
    let err = process_run(&ctx, &request("sh", &["-c", &script]))
        .await
        .expect_err("cancellation fires");
    assert_eq!(err.code, ToolErrorCode::Cancelled);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!marker.exists(), "a descendant outlived cancellation");
}
