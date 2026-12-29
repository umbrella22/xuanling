//! W1/W3 protocol tests: the compiled bridge speaks newline-delimited JSON-RPC
//! over stdio, exposes the public control tools, reports honest health
//! limits/capabilities, and maps domain failures to structured tool errors and
//! protocol failures to JSON-RPC `-32602`.

mod support;

use std::path::{Path, PathBuf};

fn write_config(temp: &Path) -> PathBuf {
    let path = temp.join("bridge-config.json");
    std::fs::write(&path, "{}").expect("write empty adapter config");
    path
}

fn start(temp: &Path) -> support::McpProcess {
    let mut process = support::McpProcess::start(&write_config(temp));
    process.initialize();
    process
}

fn health(process: &mut support::McpProcess) -> serde_json::Value {
    let response = support::call_tool(process, "harness_health", serde_json::json!({}));
    support::tool_structured(&response).clone()
}

fn doctor_report(config: &Path, expected_exit: i32) -> serde_json::Value {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harness-bridge"))
        .args(["doctor", "--config"])
        .arg(config)
        .output()
        .unwrap();
    let report = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(expected_exit), "{report}");
    report
}

#[test]
fn topology_a_tool_contract_has_exactly_six_control_tools() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut server = start(temp.path());

    let response = server.request("tools/list", None);
    let tools = response["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list returned no tools: {response}"));
    let mut names: Vec<String> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "harness_cancel".to_string(),
            "harness_continue".to_string(),
            "harness_finish".to_string(),
            "harness_health".to_string(),
            "harness_submit".to_string(),
            "harness_wait".to_string(),
        ],
        "the public surface must match the six-tool contract"
    );

    let submit = tools
        .iter()
        .find(|tool| tool["name"] == "harness_submit")
        .expect("harness_submit exists");
    let required = submit["inputSchema"]["required"]
        .as_array()
        .unwrap_or_else(|| panic!("harness_submit has no required list: {submit}"));
    assert!(
        required
            .iter()
            .any(|field| field.as_str() == Some("instance_id")),
        "harness_submit must require instance_id: {required:?}"
    );
    assert_eq!(submit["inputSchema"]["type"].as_str(), Some("object"));
    let finish = tools
        .iter()
        .find(|tool| tool["name"] == "harness_finish")
        .unwrap();
    assert_eq!(
        finish["inputSchema"]["properties"]["receipt_only"]["type"],
        "boolean"
    );
    assert_eq!(
        finish["inputSchema"]["required"],
        serde_json::json!(["job_id"])
    );

    let status = server.shutdown();
    assert!(status.success(), "bridge exited uncleanly: {status}");
}

#[test]
fn health_reports_instance_limits_and_capabilities() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut server = start(temp.path());

    let health = health(&mut server);
    let instance = health["instance_id"]
        .as_str()
        .expect("health reports instance_id");
    assert!(
        instance.starts_with("inst-"),
        "unexpected instance: {instance}"
    );

    let adapters = health["adapters"]
        .as_array()
        .unwrap_or_else(|| panic!("health reports no adapters: {health}"));
    let mut ids: Vec<&str> = adapters
        .iter()
        .map(|adapter| adapter["id"].as_str().expect("adapter id"))
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["claude", "codex", "dsh", "zcode"]);
    for adapter in adapters {
        assert_eq!(
            adapter["configured"].as_bool(),
            Some(false),
            "no adapter is configured in this instance: {adapter}"
        );
    }

    let limits = &health["limits"];
    assert!(limits["default_deadline_at"].is_null());
    assert!(limits["consumption_budget"].is_null());

    let capabilities = &health["capabilities"];
    assert_eq!(capabilities["finish_receipt_only"], true);
    for key in [
        "persistent_state",
        "cross_instance_dedupe",
        "restart_recovery",
        "process_logs_exposed",
    ] {
        assert_eq!(
            capabilities[key].as_bool(),
            Some(false),
            "capability {key} must be false: {capabilities}"
        );
    }

    let status = server.shutdown();
    assert!(status.success(), "bridge exited uncleanly: {status}");
}

#[test]
fn submit_with_unconfigured_adapter_is_a_typed_tool_error() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut server = start(temp.path());

    let instance = health(&mut server)["instance_id"]
        .as_str()
        .expect("instance id")
        .to_string();
    let response = support::call_tool(
        &mut server,
        "harness_submit",
        serde_json::json!({
            "instance_id": instance,
            "request_id": "req-adapter",
            "adapter": "codex",
            "workspace_id": "test",
            "prompt": "hello",
            "save_result": false,
        }),
    );
    assert_eq!(
        response["result"]["isError"].as_bool(),
        Some(true),
        "unconfigured adapter must be a tool-level error: {response}"
    );
    let error = support::tool_structured(&response);
    assert_eq!(error["code"].as_str(), Some("ADAPTER_UNAVAILABLE"));

    let status = server.shutdown();
    assert!(status.success(), "bridge exited uncleanly: {status}");
}

#[test]
fn unknown_jobs_distinguish_context_loss_from_not_found() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut server = start(temp.path());

    let instance = health(&mut server)["instance_id"]
        .as_str()
        .expect("instance id")
        .to_string();

    let foreign = "inst-00000000000000000000000000000000-job-x";
    let response = support::call_tool(
        &mut server,
        "harness_wait",
        serde_json::json!({"job_id": foreign}),
    );
    assert_eq!(response["result"]["isError"].as_bool(), Some(true));
    let error = support::tool_structured(&response);
    assert_eq!(error["code"].as_str(), Some("JOB_CONTEXT_LOST"));

    let unknown = format!("{instance}-job-missing");
    let response = support::call_tool(
        &mut server,
        "harness_wait",
        serde_json::json!({"job_id": unknown}),
    );
    assert_eq!(response["result"]["isError"].as_bool(), Some(true));
    let error = support::tool_structured(&response);
    assert_eq!(error["code"].as_str(), Some("JOB_NOT_FOUND"));

    let response = support::call_tool(
        &mut server,
        "harness_cancel",
        serde_json::json!({"job_id": unknown}),
    );
    assert_eq!(response["result"]["isError"].as_bool(), Some(true));
    let error = support::tool_structured(&response);
    assert_eq!(error["code"].as_str(), Some("JOB_NOT_FOUND"));

    let status = server.shutdown();
    assert!(status.success(), "bridge exited uncleanly: {status}");
}

#[test]
fn unknown_tools_and_malformed_arguments_are_invalid_params() {
    let temp = tempfile::tempdir().expect("temp dir");
    let mut server = start(temp.path());

    let response = server.request(
        "tools/call",
        Some(serde_json::json!({
            "name": "harness_events",
            "arguments": {},
        })),
    );
    assert_eq!(
        support::rpc_error_code(&response),
        -32602,
        "unknown tools are protocol errors: {response}"
    );

    // Unknown field on a closed request struct.
    let response = support::call_tool(
        &mut server,
        "harness_wait",
        serde_json::json!({"job_id": "x", "unexpected": 1}),
    );
    assert_eq!(support::rpc_error_code(&response), -32602);

    // Wrong JSON type for a required field.
    let response = support::call_tool(
        &mut server,
        "harness_wait",
        serde_json::json!({"job_id": 42}),
    );
    assert_eq!(support::rpc_error_code(&response), -32602);

    // Missing required fields.
    let response = support::call_tool(
        &mut server,
        "harness_submit",
        serde_json::json!({"request_id": "req-only"}),
    );
    assert_eq!(support::rpc_error_code(&response), -32602);

    // Unknown field on the health request.
    let response = support::call_tool(
        &mut server,
        "harness_health",
        serde_json::json!({"probe_credentials": true}),
    );
    assert_eq!(support::rpc_error_code(&response), -32602);

    let status = server.shutdown();
    assert!(status.success(), "bridge exited uncleanly: {status}");
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn doctor_and_health_agree_on_normalized_version_pins() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().unwrap();
    let codex = temp.path().join("codex");
    std::fs::write(
        &codex,
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 'codex-cli 0.172.0'\n",
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    let dsh = temp.path().join("fixture-dsh");
    symlink(support::fake_worker(), &dsh).unwrap();
    let path = temp.path().join("bridge.json");
    std::fs::write(&path, serde_json::json!({
        "workers": {
            "bare": {"kind": "codex", "program": codex, "version": "0.172.0", "ignore_user_config": true},
            "banner": {"kind": "codex", "program": codex, "version": "codex-cli 0.172.0", "ignore_user_config": true},
            "seek": {"kind": "dsh", "program": dsh, "version": "v0.4.0-rc.1"}
        }
    }).to_string()).unwrap();

    let report = doctor_report(&path, 0);
    assert_eq!(report["ok"], true);
    let mut server = support::McpProcess::start(&path);
    server.initialize();
    let health = health(&mut server);
    let workers = health["workers"].as_array().unwrap();
    for (id, token) in [
        ("bare", "0.172.0"),
        ("banner", "0.172.0"),
        ("seek", "0.4.0-rc.1"),
    ] {
        let check = &report["workers"][id];
        let worker = workers.iter().find(|worker| worker["id"] == id).unwrap();
        assert_eq!(check["version_matches"], true, "{id}");
        assert_eq!(check["detected_version"], token, "{id}");
        assert_eq!(worker["version"], check["detected_version"], "{id}");
        assert_eq!(worker["submittable"], true, "{id}");
        assert_eq!(worker["continuable"], true, "{id}");
        for field in [
            "submittable",
            "continuable",
            "session_policy",
            "continuation_session_policy",
        ] {
            assert_eq!(worker[field], check[field], "{id}.{field}");
        }
    }
    assert!(server.shutdown().success());
}

#[test]
fn doctor_preserves_measured_capabilities_for_invalid_or_stale_pins() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bridge.json");
    let qualified = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    for pin in ["not-a-version", "codex-cli 0.172.0"] {
        std::fs::write(&path, serde_json::json!({
            "workers": {"review": {
                "kind": "codex", "program": support::fake_worker(), "ignore_user_config": true, "version": pin
            }}
        }).to_string()).unwrap();
        let report = doctor_report(&path, 1);
        let check = &report["workers"]["review"];
        assert_eq!(report["ok"], false, "{pin}");
        assert_eq!(check["version_matches"], false, "{pin}");
        assert_eq!(check["detected_version"], "0.171.0", "{pin}");
        assert_eq!(check["submittable"], true, "{pin}");
        assert_eq!(check["continuable"], qualified, "{pin}");
        assert!(check.get("probe_error").is_none(), "{check}");

        if pin == "not-a-version" || qualified {
            let startup = std::process::Command::new(env!("CARGO_BIN_EXE_harness-bridge"))
                .arg("--config")
                .arg(&path)
                .output()
                .unwrap();
            let error = String::from_utf8_lossy(&startup.stderr);
            assert_eq!(startup.status.code(), Some(2), "{pin}: {error}");
            assert!(error.contains("CONFIG_INVALID"), "{pin}: {error}");
        }
    }
}

#[test]
fn named_worker_probes_and_projects_only_job_metadata() {
    use serde_json::json;

    let temp = tempfile::tempdir().expect("temp dir");
    let path = temp.path().join("bridge-config.json");
    std::fs::write(&path, json!({
        "workspaces": {"test": temp.path()},
        "results_dir": temp.path(),
        "env_allowlist": ["BRIDGE_PROBE_TEST_SECRET"],
        "adapters": {"dsh": {"program": support::fake_worker(), "version": "0.4.0-rc.2"}},
        "workers": {
            "codex-review": {"kind":"codex", "program": support::fake_worker(), "model":"fixture", "reasoning_effort":"medium", "ignore_user_config":true},
            "codex-deep": {"kind":"codex", "program": support::fake_worker(), "version":"0.160.0", "profile":"bridge-deep"}
        }
    }).to_string()).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_harness-bridge"))
        .args(["doctor", "--config"])
        .arg(&path)
        .env("BRIDGE_PROBE_TEST_SECRET", "doctor-test-value")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let doctor: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doctor["os"], std::env::consts::OS);
    assert_eq!(doctor["arch"], std::env::consts::ARCH);
    // An admission row needs public evidence for that exact worker, platform
    // and CLI version. Historical receipts can outlive a withdrawn admission.
    let evidence: serde_json::Value =
        serde_json::from_str(include_str!("../contracts/host-capabilities.json")).unwrap();
    let runs = evidence["native_worker_loopback"]["runs"]
        .as_array()
        .unwrap();
    let matrix = doctor["verified_isolation"].as_array().unwrap();
    assert!(!matrix.is_empty());
    for row in matrix {
        let worker = row["worker"].as_str().unwrap();
        let target = format!(
            "{}-{}",
            row["os"].as_str().unwrap(),
            row["arch"].as_str().unwrap()
        );
        assert!(
            runs.iter().any(|run| run["status"] == "passed"
                && run["receipt"]["platform"] == target
                && run["workers"][worker] == row["version"]),
            "missing qualification receipt: {row}"
        );
    }
    assert_eq!(
        doctor["workers"]["codex-review"]["detected_version"],
        "0.171.0"
    );
    assert_eq!(doctor["workers"]["codex-deep"]["version_matches"], false);
    assert_eq!(
        doctor["env_allowlist"]["BRIDGE_PROBE_TEST_SECRET"]["present"],
        true
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("doctor-test-value"));

    let mut server = support::McpProcess::start(&path);
    server.initialize();
    let data = health(&mut server);
    let review = data["workers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["id"] == "codex-review")
        .unwrap();
    assert_eq!(review["kind"], "codex");
    assert_eq!(review["version"], "0.171.0");
    assert_eq!(review["model"], "fixture");
    assert_eq!(review["submittable"], true);
    let blocked = data["adapters"]
        .as_array()
        .unwrap()
        .iter()
        .find(|worker| worker["id"] == "dsh")
        .unwrap();
    assert_eq!(blocked["submittable"], false);
    assert_eq!(
        blocked["blocked_code"],
        "NATIVE_SESSION_PERSISTENCE_UNSUPPORTED"
    );

    let request = json!({
        "instance_id":data["instance_id"], "request_id":"activity", "adapter":"codex-review",
        "workspace_id":"test", "prompt":json!({"scenario":"activity"}).to_string()
    });
    let submitted = support::call_tool(&mut server, "harness_submit", request.clone());
    let job_id = &support::tool_structured(&submitted)["job_id"];
    assert!(job_id.is_string(), "{submitted}");
    let max_wait = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let response = support::call_tool(
            &mut server,
            "harness_wait",
            json!({"job_id":job_id,"wait_ms":50}),
        );
        let wait = support::tool_structured(&response);
        assert_eq!(wait["state"], "pending");
        assert!(
            wait.get("steps_completed").is_none(),
            "Codex does not report DSH steps"
        );
        assert!(!wait.to_string().contains("PROCESS-ONLY-MARKER"));
        if wait["protocol_events_seen"] == 1 {
            assert!(wait["job_elapsed_ms"].is_u64());
            assert!(wait["last_activity_age_ms"].is_u64());
            assert!(wait["elapsed_ms"].is_u64());
            break;
        }
        assert!(
            std::time::Instant::now() < max_wait,
            "worker activity never observed"
        );
    }
    let response = support::call_tool(&mut server, "harness_cancel", json!({"job_id":job_id}));
    assert_eq!(
        support::tool_structured(&response)["result"]["cleanup"]["confirmed"],
        true
    );

    let mut request = request;
    request["request_id"] = json!("usage");
    request["prompt"] = json!(json!({"scenario":"success","report_usage":true}).to_string());
    request["save_result"] = json!(true);
    let submitted = support::call_tool(&mut server, "harness_submit", request);
    let job_id = &support::tool_structured(&submitted)["job_id"];
    let settled = support::call_tool(
        &mut server,
        "harness_wait",
        json!({"job_id":job_id,"wait_ms":5000}),
    );
    let wait = support::tool_structured(&settled);
    assert!(wait.get("job_elapsed_ms").is_none());
    let result = &wait["result"];
    assert_eq!(result["worker_final_output"], "OK");
    assert_eq!(
        result["usage"],
        json!({"input_tokens":12,"cached_input_tokens":0,"output_tokens":4,"reasoning_output_tokens":2})
    );
    assert!(result["duration_ms"].is_u64());
    let report =
        std::fs::read_to_string(result["report_path"].as_str().expect("report path")).unwrap();
    assert!(report.contains(&format!("duration_ms: {}\n", result["duration_ms"])));
    assert!(report.contains("usage: {"));
    assert!(!report.contains("PROCESS-ONLY-MARKER"));
    assert!(server.shutdown().success());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn topology_a_cross_review_releases_slot_and_finishes_once() {
    use serde_json::json;

    let temp = tempfile::tempdir().expect("workspace");
    let results = temp.path().join("results");
    std::fs::create_dir(&results).unwrap();
    let config = temp.path().join("bridge-config.json");
    std::fs::write(&config, json!({
        "workspaces": {"test":temp.path()},
        "results_dir": results,
        "max_active_jobs": 1,
        "workers": {"worker": {"kind":"codex", "program":support::fake_worker(), "version":"0.171.0", "ignore_user_config":true}}
    }).to_string()).unwrap();
    let mut server = support::McpProcess::start(&config);
    server.initialize();
    let instance_id = health(&mut server)["instance_id"].clone();
    let submit = |request_id: &str, continuable: bool| {
        json!({
            "instance_id":instance_id, "request_id":request_id, "adapter":"worker", "workspace_id":"test",
            "continuable":continuable, "save_result":continuable,
            "prompt":json!({"scenario": if continuable { "session" } else { "success" }, "text":"FIRST", "scratch_marker":temp.path().join("scratch-path")}).to_string()
        })
    };
    let submitted = support::call_tool(&mut server, "harness_submit", submit("multi", true));
    let job = support::tool_structured(&submitted)["job_id"].clone();
    assert!(job.is_string(), "multi-turn submission failed: {submitted}");
    let waited = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
    let first = support::tool_structured(&waited);
    assert_eq!(first["state"], "turn_ready", "{waited}");
    assert_eq!(first["turn"], 1);
    assert_eq!(first["turn_result"]["worker_output"], "FIRST");
    assert!(
        !first
            .to_string()
            .contains("00000000-0000-4000-8000-000000000001")
    );
    assert_eq!(std::fs::read_dir(&results).unwrap().count(), 0);

    let next = support::call_tool(&mut server, "harness_submit", submit("review", false));
    let reviewer = support::tool_structured(&next)["job_id"].clone();
    assert!(
        reviewer.is_string(),
        "suspended job kept its active slot: {next}"
    );
    let reviewed = support::call_tool(&mut server, "harness_wait", json!({"job_id":reviewer}));
    assert_eq!(support::tool_structured(&reviewed)["state"], "final");

    let followup = json!({"job_id":job,"request_id":"second","prompt":json!({"scenario":"session", "text":"SECOND"}).to_string()});
    let response = support::call_tool(&mut server, "harness_continue", followup.clone());
    assert_eq!(support::tool_structured(&response)["turn"], 2);
    let replay = support::call_tool(&mut server, "harness_continue", followup);
    assert_eq!(support::tool_structured(&replay)["turn"], 2);
    assert_eq!(support::tool_structured(&replay)["reused"], true);
    let waited = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
    let turn = support::tool_structured(&waited);
    assert_eq!(turn["state"], "turn_ready");
    assert_eq!(turn["turn_result"]["worker_output"], "SECOND");
    assert!(!turn.to_string().contains("FIRST"));
    assert_eq!(turn["turn_result"]["usage"]["input_tokens"], 12);

    let finished = support::call_tool(&mut server, "harness_finish", json!({"job_id":job}));
    let final_result = support::tool_structured(&finished);
    assert_eq!(final_result["status"], "completed");
    assert_eq!(final_result["worker_final_output"], "SECOND");
    assert_eq!(final_result["usage"]["input_tokens"], 24);
    assert_eq!(final_result["cleanup"]["confirmed"], true);
    let scratch = std::fs::read_to_string(temp.path().join("scratch-path")).unwrap();
    assert!(!Path::new(&scratch).exists(), "job scratch leaked");
    let replay = support::call_tool(&mut server, "harness_finish", json!({"job_id":job}));
    assert_eq!(support::tool_structured(&replay), final_result);
    assert_eq!(std::fs::read_dir(&results).unwrap().count(), 1);
    assert!(server.shutdown().success());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn compact_finish_preserves_full_result_and_report() {
    use serde_json::{Value, json};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bridge.json");
    std::fs::write(&path, json!({
        "workspaces":{"test":temp.path()}, "results_dir":temp.path(),
        "adapters":{"codex":{"program":support::fake_worker(),"version":"0.171.0","ignore_user_config":true}}
    }).to_string()).unwrap();
    let mut server = support::McpProcess::start(&path);
    server.initialize();
    let instance = health(&mut server)["instance_id"].clone();
    let answer = "receipt-canary. ".repeat(1024);
    let response = support::call_tool(
        &mut server,
        "harness_submit",
        json!({
            "instance_id":instance, "request_id":"compact", "workspace_id":"test", "adapter":"codex",
            "continuable":true, "save_result":true,
            "prompt":json!({"scenario":"session","text":answer}).to_string()
        }),
    );
    let job = support::tool_structured(&response)["job_id"].clone();
    let wait = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
    assert_eq!(
        support::tool_structured(&wait)["turn_result"]["worker_output"],
        answer
    );
    let compact = json!({"job_id":job,"receipt_only":true});
    let receipt = support::call_tool(&mut server, "harness_finish", compact.clone());
    let compact_bytes = server.last_response_bytes;
    assert!(
        receipt["error"].is_null(),
        "compact finish rejected: {receipt}"
    );
    let facts = support::tool_structured(&receipt);
    assert_eq!(facts["cleanup"]["confirmed"], true);
    assert_eq!(facts["output_complete"], true);
    assert!(facts.get("worker_final_output").is_none());
    assert!(!receipt.to_string().contains("receipt-canary"));
    let fallback: Value =
        serde_json::from_str(receipt["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&fallback, facts);
    let full = support::call_tool(&mut server, "harness_finish", json!({"job_id":job}));
    let full_bytes = server.last_response_bytes;
    let full_fallback: Value =
        serde_json::from_str(full["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(full_fallback["worker_final_output"], answer);
    let mut full_facts = support::tool_structured(&full).clone();
    assert_eq!(
        full_facts
            .as_object_mut()
            .unwrap()
            .remove("worker_final_output"),
        Some(json!(answer))
    );
    assert_eq!(&full_facts, facts);
    let again = support::call_tool(&mut server, "harness_finish", compact);
    assert_eq!(support::tool_structured(&again), facts);
    let report = std::fs::read_to_string(facts["report_path"].as_str().unwrap()).unwrap();
    assert!(report.contains(&answer));
    assert!(full_bytes - compact_bytes >= answer.len() * 2);
    eprintln!(
        "finish answer bytes (structured/text): full={0}/{0}, receipt=0/0; JSON-RPC frame bytes (no newline): full={full_bytes}, receipt={compact_bytes}",
        answer.len()
    );
    assert!(server.shutdown().success());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn dsh_pending_counts_native_envelopes_and_step_ends_without_text() {
    use serde_json::json;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bridge.json");
    let release = temp.path().join("release");
    let program = temp.path().join("fixture-dsh");
    std::os::unix::fs::symlink(support::fake_worker(), &program).unwrap();
    std::fs::write(&path, json!({
        "workspaces":{"test":temp.path()}, "adapters":{"dsh":{"program":program,"version":"0.4.0-rc.1"}}
    }).to_string()).unwrap();
    let mut server = support::McpProcess::start(&path);
    server.initialize();
    let instance = health(&mut server)["instance_id"].clone();
    let first = support::call_tool(
        &mut server,
        "harness_submit",
        json!({
            "instance_id":instance, "request_id":"steps", "adapter":"dsh", "workspace_id":"test",
            "continuable":true, "prompt":json!({"release":release,"steps":2}).to_string()
        }),
    );
    let job = support::tool_structured(&first)["job_id"].clone();
    for turn in 1..=2 {
        let steps = 3 - turn;
        if turn == 2 {
            let follow = support::call_tool(
                &mut server,
                "harness_continue",
                json!({
                    "job_id":job, "request_id":"fewer-steps",
                    "prompt":json!({"release":release,"steps":steps}).to_string()
                }),
            );
            assert_eq!(support::tool_structured(&follow)["turn"], turn);
        }
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(4);
        loop {
            let pending = support::call_tool(
                &mut server,
                "harness_wait",
                json!({"job_id":job,"wait_ms":30}),
            );
            let facts = support::tool_structured(&pending);
            assert_eq!(facts["state"], "pending");
            assert_eq!(facts["turn"], turn);
            assert!(!pending.to_string().contains("DSH-PRIVATE-MARKER"));
            if facts["protocol_events_seen"] == 2 + steps * 2 && facts["steps_completed"] == steps {
                break;
            }
            assert!(
                std::time::Instant::now() < limit,
                "incorrect DSH counters: {facts}"
            );
        }
        std::fs::write(&release, "").unwrap();
        let done = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
        let done = support::tool_structured(&done);
        assert_eq!(done["state"], "turn_ready");
        assert_eq!(done["turn_result"]["worker_output"], "OK");
        assert!(done.get("steps_completed").is_none());
        std::fs::remove_file(&release).unwrap();
    }
    let finish = support::call_tool(
        &mut server,
        "harness_finish",
        json!({"job_id":job,"receipt_only":true}),
    );
    assert_eq!(
        support::tool_structured(&finish)["cleanup"]["confirmed"],
        true
    );
    assert!(server.shutdown().success());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn topology_a_conflicting_session_stays_out_of_tool_result_and_report() {
    use serde_json::json;

    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("bridge-config.json");
    std::fs::write(&config, json!({
        "workspaces": {"test":temp.path()},
        "results_dir": temp.path(),
        "workers": {"worker": {"kind":"codex", "program":support::fake_worker(), "version":"0.171.0", "ignore_user_config":true}}
    }).to_string()).unwrap();
    let mut server = support::McpProcess::start(&config);
    server.initialize();
    let instance_id = health(&mut server)["instance_id"].clone();
    for (request_id, conflicting) in [
        ("conflict", "00000000-0000-4000-8000-000000000002"),
        ("malformed", "invalid/private-session-marker"),
    ] {
        let submitted = support::call_tool(
            &mut server,
            "harness_submit",
            json!({
                "instance_id":instance_id, "request_id":request_id, "adapter":"worker", "workspace_id":"test",
                "continuable":true, "save_result":true,
                "prompt":json!({"scenario":"session", "conflicting_session_id":conflicting}).to_string()
            }),
        );
        let job = support::tool_structured(&submitted)["job_id"].clone();
        assert!(job.is_string(), "submission failed: {submitted}");
        let waited = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
        let wait = support::tool_structured(&waited);
        assert_eq!(wait["state"], "final");
        let result = &wait["result"];
        assert_eq!(result["status"], "failed");
        assert!(result["worker_final_output"].is_null());
        let report = std::fs::read_to_string(result["report_path"].as_str().unwrap()).unwrap();
        assert!(!waited.to_string().contains(conflicting), "{waited}");
        assert!(!report.contains(conflicting), "{report}");
        assert_eq!(result["error"]["code"], "STREAM_INCOMPLETE");
        assert_eq!(result["cleanup"]["confirmed"], true);
    }
    assert!(server.shutdown().success());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn topology_a_zcode_reports_redaction_on_the_published_answer() {
    use serde_json::json;

    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("bridge-config.json");
    let worker = support::fake_worker();
    std::fs::write(&config, json!({
        "workspaces": {"test":temp.path()},
        "results_dir": temp.path(),
        "workers": {"worker": {"kind":"zcode", "runner":worker, "script":worker, "version":"0.18.0", "mode":"plan"}}
    }).to_string()).unwrap();
    let mut server = support::McpProcess::start(&config);
    server.initialize();
    let instance_id = health(&mut server)["instance_id"].clone();
    let native_id = "sess_native_session_canary";
    for (request_id, text, expected_redacted, expected_output) in [
        ("echo", native_id, true, "[REDACTED]"),
        ("plain", "OK", false, "OK"),
    ] {
        let submitted = support::call_tool(
            &mut server,
            "harness_submit",
            json!({
                "instance_id":instance_id, "request_id":request_id, "adapter":"worker", "workspace_id":"test",
                "continuable":true, "save_result":true,
                "prompt":json!({"session_id":native_id, "text":text, "stderr": "secret: sk-only-in-stderr-canary"}).to_string()
            }),
        );
        let job = support::tool_structured(&submitted)["job_id"].clone();
        assert!(job.is_string(), "submission failed: {submitted}");
        let waited = support::call_tool(&mut server, "harness_wait", json!({"job_id":job}));
        let wait = support::tool_structured(&waited);
        assert_eq!(wait["state"], "turn_ready", "{waited}");
        assert_eq!(wait["turn_result"]["worker_output"], expected_output);
        assert_eq!(
            wait["turn_result"]["redacted"], expected_redacted,
            "{waited}"
        );
        assert_eq!(wait["turn_result"]["output_complete"], !expected_redacted);
        assert!(!waited.to_string().contains(native_id));
        let finished = support::call_tool(&mut server, "harness_finish", json!({"job_id":job}));
        let result = support::tool_structured(&finished);
        assert_eq!(result["worker_final_output"], expected_output);
        assert_eq!(result["redacted"], expected_redacted);
        assert_eq!(result["output_complete"], !expected_redacted);
        let report = std::fs::read_to_string(result["report_path"].as_str().unwrap()).unwrap();
        assert!(
            report.contains(&format!("redacted: {expected_redacted}\n")),
            "{report}"
        );
        assert!(report.contains(expected_output));
        assert!(!report.contains(native_id));
    }
    assert!(server.shutdown().success());
}
