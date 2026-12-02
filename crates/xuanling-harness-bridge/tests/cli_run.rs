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
fn cli_run_checks_stale_pins_only_for_qualified_private_storage() {
    let temp = tempfile::tempdir().unwrap();

    // The fake worker actually reports 0.171.0.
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
            r#"{"scenario":"success","text":"ordinary-single-turn"}"#,
        ])
        .output()
        .unwrap();
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["code"], "CONFIG_INVALID");
        assert!(
            err["message"]
                .as_str()
                .unwrap()
                .contains("detected 0.171.0")
        );
    } else {
        // No private storage for this target: a valid pin is not probed.
        assert_eq!(out.status.code(), Some(0));
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["worker_final_output"], "ordinary-single-turn");
        assert_eq!(result["cleanup"]["confirmed"], true);
    }
}

#[test]
fn cli_run_preflight_errors_exit_two_without_stdout() {
    let temp = tempfile::tempdir().unwrap();
    // Escaping task_file fails with PATH_OUTSIDE_ROOT and exit 2.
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

    // Omitting --workspace when config defines 2 workspaces exits 2.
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

    // Oversized --prompt-stdin exceeds max_prompt_bytes and exits 2.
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

#[test]
fn cli_run_argv_errors_are_json_without_echoing_values() {
    let private = "private-prompt-or-option-value";
    for (prefix, options) in [
        (vec!["run"], vec![]),
        (vec!["run"], vec!["--prompt", private, "--prompt-stdin"]),
        (
            vec!["--config=unused", "run"],
            vec!["--prompt", private, "--output", private],
        ),
    ] {
        let out = Command::new(bridge_bin())
            .args(prefix)
            .args(["--config", "unused", "--worker", "review"])
            .args(options)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&out.stderr).contains(private));
        let error: Value = serde_json::from_slice(&out.stderr).expect("run argument error JSON");
        assert_eq!(error["code"], "INVALID_REQUEST");
        assert!(error["message"].is_string());
    }
}

#[test]
fn help_version_and_non_run_parse_errors_keep_clap_behavior() {
    for (args, needle) in [
        (vec!["--help"], "Usage:"),
        (vec!["run", "--help"], "--prompt-stdin"),
        (vec!["--version"], env!("CARGO_PKG_VERSION")),
    ] {
        let out = Command::new(bridge_bin()).args(args).output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).contains(needle));
        assert!(out.stderr.is_empty());
    }
    for args in [vec!["doctor"], vec!["--config", "run", "--unknown"]] {
        let out = Command::new(bridge_bin()).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("Usage:"));
    }
}

fn disconnected_pipe_writer() -> std::io::PipeWriter {
    // A concurrently spawning test can inherit the reader between pipe() and
    // FD_CLOEXEC on macOS. Only pass a pipe that the OS has actually reported
    // broken. No Bridge invocation is retried.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let (reader, mut writer) = std::io::pipe().unwrap();
        drop(reader);
        match writer.write(b"x") {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return writer,
            Ok(1) if std::time::Instant::now() < deadline => continue,
            other => panic!("could not establish a disconnected output pipe: {other:?}"),
        }
    }
}

fn assert_closed_stdout_fails(format: &str) {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let prompt = json!({"scenario":"success","text":"private-worker-answer"}).to_string();
    let out = Command::new(bridge_bin())
        .arg("run")
        .arg("--config")
        .arg(config)
        .args([
            "--worker", "review", "--prompt", &prompt, "--output", format,
        ])
        .stdout(disconnected_pipe_writer())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{format} stdout delivery");
    let error: Value = serde_json::from_slice(&out.stderr).expect("safe delivery error JSON");
    assert_eq!(error["code"], "OUTPUT_WRITE_FAILED");
    assert!(error["message"].as_str().unwrap().contains("stdout"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("private-worker-answer"));
}

#[test]
fn cli_run_reports_json_delivery_failure() {
    assert_closed_stdout_fails("json");
}

#[test]
fn cli_run_reports_text_delivery_failure() {
    assert_closed_stdout_fails("text");
}

#[test]
fn cli_run_closed_combined_output_still_exits_one() {
    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let writer = disconnected_pipe_writer();
    let status = Command::new(bridge_bin())
        .arg("run")
        .arg("--config")
        .arg(config)
        .args([
            "--worker",
            "review",
            "--prompt",
            r#"{"scenario":"success"}"#,
        ])
        .stdout(writer.try_clone().unwrap())
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

#[test]
fn codex_api_key_env_requires_explicit_forwarding_and_redaction() {
    const NAME: &str = "BRIDGE_FIXTURE_CUSTOM_KEY";
    const VALUE: &str = "only-a-synthetic-value";
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.json");
    for (table, worker) in [("workers", "review"), ("adapters", "codex")] {
        for (forward, redact) in [(true, false), (false, true), (true, true)] {
            let mut codex = json!({"program": support::fake_worker(), "version": "0.171.0",
                "api_base_url": "http://127.0.0.1:1/v1", "api_key_env": NAME});
            if table == "workers" {
                codex["kind"] = json!("codex");
            }
            std::fs::write(
                &path,
                json!({
                    "workspaces":{"test":temp.path()}, (table):{(worker):codex},
                    "env_allowlist": if forward { vec![NAME] } else { vec![] },
                    "secret_env": if redact { vec![NAME] } else { vec![] }
                })
                .to_string(),
            )
            .unwrap();
            let valid = forward && redact;
            for mode in ["doctor", "run"] {
                let mut cmd = Command::new(bridge_bin());
                cmd.args([mode, "--config"]).arg(&path);
                if mode == "run" {
                    cmd.args(["--worker", worker, "--prompt", r#"{"scenario":"success"}"#]);
                }
                if valid {
                    cmd.env_remove(NAME);
                } else {
                    cmd.env(NAME, VALUE);
                }
                let out = cmd.output().unwrap();
                for bytes in [&out.stdout, &out.stderr] {
                    assert!(!String::from_utf8_lossy(bytes).contains(VALUE));
                }
                if valid {
                    assert!(
                        out.status.success(),
                        "{table} {mode}: names are sufficient for config validation"
                    );
                    if mode == "doctor" {
                        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                        assert_eq!(report["env_allowlist"][NAME]["present"], false);
                    }
                } else {
                    let error = if mode == "doctor" {
                        assert_eq!(
                            out.status.code(),
                            Some(1),
                            "{table} doctor accepted incomplete lists"
                        );
                        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                        assert_eq!(report["ok"], false);
                        assert_eq!(report["workers"], json!({}), "rejected before probing");
                        report["config_error"].clone()
                    } else {
                        assert_eq!(out.status.code(), Some(2));
                        assert!(out.stdout.is_empty());
                        serde_json::from_slice(&out.stderr).unwrap()
                    };
                    assert_eq!(error["code"], "CONFIG_INVALID");
                    let missing = if forward {
                        "secret_env"
                    } else {
                        "env_allowlist"
                    };
                    assert!(error["message"].as_str().unwrap().contains(missing));
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn cli_run_sigterm_during_probe_reaps_tree_without_accepting_a_job() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let probe = temp.path().join("worker");
    std::fs::write(
        &probe,
        r#"#!/bin/sh
if [ "$1" != "--version" ]; then touch dispatched; exit 1; fi
sleep 2 &
echo "$$" > ready.tmp && mv ready.tmp ready
wait
touch finished-normally
echo 'codex-cli 0.171.0'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = temp.path().join("config.json");
    std::fs::write(
        &path,
        json!({
            "workspaces":{"test":temp.path()}, "results_dir":temp.path(),
            "workers":{"review":{"kind":"codex","program":probe}}
        })
        .to_string(),
    )
    .unwrap();
    let child = Command::new(bridge_bin())
        .current_dir(temp.path())
        .arg("run")
        .arg("--config")
        .arg(path)
        .args([
            "--worker",
            "review",
            "--prompt",
            "private-task",
            "--save-result",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let ready = temp.path().join("ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ready.exists() {
        assert!(std::time::Instant::now() < deadline, "probe never started");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let pgid = std::fs::read_to_string(ready)
        .unwrap()
        .trim()
        .parse::<libc::pid_t>()
        .unwrap();
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let out = child.wait_with_output().unwrap();
    // The whole test-owned group must already be gone when the CLI exits.
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        panic!(
            "version probe group survived preflight cancellation, status={}",
            out.status
        );
    }
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stdout.is_empty(),
        "no job exists to produce a FinalResult"
    );
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["code"], "INTERRUPTED");
    assert!(
        !temp.path().join("finished-normally").exists(),
        "cancel waited for normal probe exit"
    );
    assert!(!temp.path().join("dispatched").exists());
    assert!(
        !temp.path().read_dir().unwrap().any(|p| p
            .unwrap()
            .path()
            .extension()
            .is_some_and(|e| e == "md"))
    );
}

#[cfg(unix)]
#[test]
fn cli_run_sigint_while_reading_stdin_does_not_wait_for_eof() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let temp = tempfile::tempdir().unwrap();
    let config = write_codex_config(temp.path(), serde_json::Map::new());
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"x").unwrap();
    let mut child = Command::new(bridge_bin())
        .arg("run")
        .arg("--config")
        .arg(config)
        .args(["--worker", "review", "--prompt-stdin"])
        .stdin(reader.try_clone().unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Only the CLI reads the pipe. Wait for it to consume the byte, then keep
    // the writer open so neither a real EOF nor a timeout can cause success.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut unread: libc::c_int = 0;
        assert_eq!(
            unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut unread) },
            0
        );
        if unread == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "run never read stdin");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let exited_before_eof = child.try_wait().unwrap().is_some();
    drop(writer);
    let out = child.wait_with_output().unwrap();
    assert!(exited_before_eof, "interrupted run waited for stdin EOF");
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    let error: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(error["code"], "INTERRUPTED");
}
