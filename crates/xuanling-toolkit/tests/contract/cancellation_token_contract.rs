//! `tokio_util::sync::CancellationToken` as a first-class cancellation handle
//! (feature `tokio-util`).

#![cfg(feature = "tokio-util")]

use std::path::PathBuf;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use xuanling_toolkit::{InvocationContext, PathContext};

fn ctx(token: CancellationToken) -> InvocationContext {
    InvocationContext::new(
        PathContext::new(PathBuf::from(".")),
        xuanling_toolkit::FilesystemScope::Unrestricted,
        crate::support::state(),
    )
    .with_cancellation_token(token)
}

#[tokio::test]
async fn token_cancellation_is_observed_by_is_cancelled_and_the_wait_future() {
    let token = CancellationToken::new();
    let ctx = ctx(token.clone());
    assert!(!ctx.cancellation().is_cancelled());
    let wait = ctx.cancellation_blocking();
    token.cancel();
    tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .expect("wait future completes once the token is cancelled");
    assert!(ctx.cancellation().is_cancelled());
}

#[tokio::test]
async fn a_child_token_cancelled_through_its_parent_is_observed() {
    let parent = CancellationToken::new();
    let ctx = ctx(parent.child_token());
    let wait = ctx.cancellation_blocking();
    parent.cancel();
    tokio::time::timeout(Duration::from_secs(1), wait)
        .await
        .expect("parent cancellation reaches the child");
}

#[cfg(unix)]
#[tokio::test]
async fn token_cancellation_stops_a_running_process() {
    use std::collections::BTreeMap;
    use std::time::Instant;
    use xuanling_toolkit::ToolErrorCode;
    use xuanling_toolkit::process::{ProcessRunRequest, ProcessStreamMode, process_run};

    let token = CancellationToken::new();
    let ctx = ctx(token.clone());
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        canceller.cancel();
    });
    let start = Instant::now();
    let err = process_run(
        &ctx,
        &ProcessRunRequest {
            deterministic: false,
            program: "sleep".to_string(),
            args: vec!["30".to_string()],
            cwd: None,
            env: BTreeMap::new(),
            remove_env: Vec::new(),
            inherit_env: false,
            stdin: None,
            stdout: ProcessStreamMode::Null,
            stderr: ProcessStreamMode::Null,
            preview_max_bytes: None,
            timeout_ms: None,
            env_seed: None,
        },
    )
    .await
    .expect_err("cancelled run is an error");
    assert_eq!(err.code, ToolErrorCode::Cancelled);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "cancellation must stop the child promptly, took {:?}",
        start.elapsed()
    );
}
