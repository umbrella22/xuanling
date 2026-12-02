//! End-to-end tests for the `harness-bridge run` one-shot CLI subcommand.

mod support;

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn bridge_bin() -> &'static str {
    env!("CARGO_BIN_EXE_harness-bridge")
}

fn write_codex_config(
    dir: &std::path::Path,
    extra: serde_json::Map<String, Value>,
) -> std::path::PathBuf {
    let mut base = serde_json::Map::new();
    base.insert("workspaces".to_string(), json!({ "test": dir }));
    base.insert(
        "workers".to_string(),
        json!({
            "review": {
                "kind": "codex",
                "program": support::fake_worker(),
                "version": "0.171.0",
                "ignore_user_config": false
            }
        }),
    );
    for (k, v) in extra {
        base.insert(k, v);
    }
    let path = dir.join("bridge.json");
    std::fs::write(&path, Value::Object(base).to_string()).unwrap();
    path
}

#[test]
fn cli_run_prompt_json_returns_final_result_and_exits_zero() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let prompt = json!({
        "scenario": "success",
        "text": "CLI-JSON-OK",
        "report_usage": true
    })
    .to_string();

    let output = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--workspace",
            "test",
            "--prompt",
            &prompt,
        ])
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["harness"], "codex");
    assert_eq!(result["worker_final_output"], "CLI-JSON-OK");
    assert_eq!(result["output_complete"], true);
    assert_eq!(result["cleanup"]["confirmed"], true);
    assert_eq!(result["usage"]["input_tokens"], 12);
    assert!(result["report_path"].is_null());
}

#[test]
fn cli_run_prompt_stdin_sole_workspace_and_text_output() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let prompt = json!({
        "scenario": "success",
        "text": "CLI-TEXT-STDIN-OK"
    })
    .to_string();

    let mut child = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt-stdin",
            "--output",
            "text",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "CLI-TEXT-STDIN-OK\n"
    );
}

#[test]
fn cli_run_task_file_and_save_result_publishes_report() {
    let temp = tempfile::tempdir().unwrap();
    let results = temp.path().join("results");
    std::fs::create_dir(&results).unwrap();
    std::fs::write(
        temp.path().join("task.json"),
        json!({"scenario": "success", "text": "FROM-TASK-FILE"}).to_string(),
    )
    .unwrap();
    let mut extra = serde_json::Map::new();
    extra.insert("results_dir".to_string(), json!(results));
    let config = write_codex_config(temp.path(), extra);

    let output = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--workspace",
            "test",
            "--task-file",
            "task.json",
            "--save-result",
        ])
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["worker_final_output"], "FROM-TASK-FILE");
    let report_path = result["report_path"].as_str().unwrap();
    let report = std::fs::read_to_string(report_path).unwrap();
    assert!(report.contains("FROM-TASK-FILE"));
}

#[test]
fn cli_run_preflight_errors_exit_two_without_stdout() {
    let temp = tempfile::tempdir().unwrap();

    // 1. Stale isolated pin fails RuntimeConfig::load with exit 2.
    let stale_cfg = temp.path().join("stale.json");
    std::fs::write(
        &stale_cfg,
        json!({
            "workspaces": { "test": temp.path() },
            "workers": {
                "review": {
                    "kind": "codex",
                    "program": support::fake_worker(),
                    "version": "0.172.0",
                    "ignore_user_config": true
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let out = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            stale_cfg.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "CONFIG_INVALID");

    // 2. Escaping task_file fails with PATH_OUTSIDE_ROOT and exit 2.
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("escape.txt");
    std::fs::write(&outside_file, "secret").unwrap();
    let cfg = write_codex_config(temp.path(), serde_json::Map::new());
    let out = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            cfg.to_str().unwrap(),
            "--worker",
            "review",
            "--task-file",
            outside_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "PATH_OUTSIDE_ROOT");

    // 3. Omitting --workspace when config defines 2 workspaces exits 2.
    let mut extra = serde_json::Map::new();
    extra.insert(
        "workspaces".to_string(),
        json!({ "a": temp.path(), "b": outside_dir.path() }),
    );
    let multi_ws_cfg = write_codex_config(temp.path(), extra);
    let out = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            multi_ws_cfg.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt",
            "hi",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "INVALID_REQUEST");

    // 4. Oversized --prompt-stdin exceeds max_prompt_bytes and exits 2.
    let mut small_extra = serde_json::Map::new();
    small_extra.insert("max_prompt_bytes".to_string(), json!(16));
    let small_cfg = write_codex_config(temp.path(), small_extra);
    let mut child = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            small_cfg.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"this prompt is definitely longer than sixteen bytes")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["code"], "INVALID_REQUEST");
}

#[test]
fn cli_run_worker_failure_exits_one_with_final_json_on_stdout() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let prompt = json!({
        "message": "rate limit reached (429)",
        "stderr": "upstream 429"
    })
    .to_string();

    let json_out = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt",
            &prompt,
        ])
        .output()
        .unwrap();
    assert_eq!(json_out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["error"]["code"], "RATE_LIMIT");
    assert_eq!(result["cleanup"]["confirmed"], true);

    let text_out = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt",
            &prompt,
            "--output",
            "text",
        ])
        .output()
        .unwrap();
    assert_eq!(text_out.status.code(), Some(1));
    assert!(text_out.stdout.is_empty());
    let err_result: Value = serde_json::from_slice(&text_out.stderr).unwrap();
    assert_eq!(err_result["status"], "failed");
    assert_eq!(err_result["error"]["code"], "RATE_LIMIT");
}

#[cfg(unix)]
#[test]
fn cli_run_sigterm_cancels_worker_and_confirms_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let pid_file = temp.path().join("worker.pid");
    let prompt = json!({
        "scenario": "silent",
        "pid_file": pid_file
    })
    .to_string();

    let child = Command::new(bridge_bin())
        .args([
            "run",
            "--config",
            config.to_str().unwrap(),
            "--worker",
            "review",
            "--prompt",
            &prompt,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !pid_file.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "worker did not write pid_file before timeout"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let worker_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    // Signal the bridge process with SIGTERM; it must cancel the worker and confirm cleanup.
    let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "failed to send SIGTERM to bridge");

    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["cleanup"]["confirmed"], true);

    // Confirm the contained worker PID is gone.
    let alive = unsafe { libc::kill(worker_pid, 0) };
    assert_eq!(alive, -1, "worker process {worker_pid} survived SIGTERM");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}
