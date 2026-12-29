//! Native session modes are independent of Markdown export.
use std::sync::Arc;

use xuanling_harness_bridge::config::{BridgeConfig, RuntimeConfig};
use xuanling_harness_bridge::jobs::Registry;
use xuanling_harness_bridge::task::{FrozenTask, SubmitInput};

fn runtime(root: &std::path::Path) -> RuntimeConfig {
    let program = std::env::current_exe().expect("test executable");
    let raw: BridgeConfig = serde_json::from_value(serde_json::json!({
        "workspaces": {"test": root},
        "adapters": {
            "codex": {"program": program, "version": "0.165.0"},
            "claude": {"program": program, "version": "2.1.311"},
            "dsh": {"program": program, "version": "0.4.0-rc.2"},
            "zcode": {"runner": program, "script": program, "version": "0.17.0", "mode": "plan"}
        }
    }))
    .expect("config");
    RuntimeConfig::from_config(raw).expect("runtime")
}

fn task(root: &std::path::Path, adapter: &str, save_result: bool) -> FrozenTask {
    FrozenTask {
        adapter: adapter.to_string(),
        workspace_id: "test".to_string(),
        workspace_root: root.to_path_buf(),
        prompt: "Return the final answer".to_string(),
        input_sha256: String::new(),
        task_file: None,
        save_result,
        deadline_at: None,
        relative_timeout: None,
        payload_fingerprint: String::new(),
    }
}

#[test]
fn final_md_selection_cannot_enable_codex_or_claude_native_sessions() {
    let dir = tempfile::tempdir().expect("directory");
    let runtime = runtime(dir.path());
    for save_result in [false, true] {
        for (adapter, flag) in [
            ("codex", "--ephemeral"),
            ("claude", "--no-session-persistence"),
        ] {
            let plan = runtime
                .adapter(adapter)
                .expect("adapter")
                .plan(&task(dir.path(), adapter, save_result))
                .expect("plan");
            assert!(
                plan.args.iter().any(|arg| arg == flag),
                "{adapter} must disable native session persistence even with save_result={save_result}"
            );
        }
    }
}

#[test]
fn unverified_native_persistence_policy_rejects_before_job_acceptance() {
    let dir = tempfile::tempdir().expect("directory");
    let registry = Registry::new(Arc::new(runtime(dir.path())));
    for adapter in ["dsh", "zcode"] {
        let request = SubmitInput {
            instance_id: registry.instance_id().to_string(),
            request_id: format!("no-native-session-{adapter}"),
            adapter: adapter.to_string(),
            workspace_id: "test".to_string(),
            prompt: Some("Return the final answer".to_string()),
            task_file: None,
            save_result: false,
            deadline_at: None,
            deadline_ms: None,
        };
        let error = registry
            .submit(request)
            .expect_err("unverified persistence policy must reject");
        assert_eq!(
            error.code.as_str(),
            "NATIVE_SESSION_PERSISTENCE_UNSUPPORTED"
        );
        assert_eq!(registry.retained_jobs(), 0, "rejection cannot retain a job");
        assert!(
            registry
                .config
                .adapter(adapter)
                .expect("adapter")
                .plan(&task(dir.path(), adapter, false))
                .is_err()
        );
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[tokio::test]
async fn stale_version_pin_cannot_enable_private_session_policy() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bridge.json");
    // The fixture reports 0.171.0; a stale declaration of another qualified
    // build must not stand in for the executable actually being launched.
    std::fs::write(&path, serde_json::json!({
        "workers": {"review": {"kind":"codex", "program":env!("CARGO_BIN_EXE_harness-bridge-fake-worker"),
                                "version":"0.172.0", "ignore_user_config":true}}
    }).to_string()).unwrap();
    let error = RuntimeConfig::load(Some(&path))
        .await
        .err()
        .expect("stale isolated CLI pin admitted");
    assert_eq!(error.code.as_str(), "CONFIG_INVALID");
    assert!(
        error.message.contains("review")
            && error.message.contains("0.172.0")
            && error.message.contains("0.171.0"),
        "{error}"
    );
}

#[tokio::test]
async fn invalid_version_pin_is_rejected_by_both_runtime_constructors() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("bridge.json");
    let raw = serde_json::json!({
        "adapters": {"codex": {
            "program": env!("CARGO_BIN_EXE_harness-bridge-fake-worker"),
            "version": "not-a-version"
        }}
    });
    std::fs::write(&path, raw.to_string()).unwrap();
    for (entry, result) in [
        ("load", RuntimeConfig::load(Some(&path)).await),
        (
            "from_config",
            RuntimeConfig::from_config(serde_json::from_value(raw).unwrap()),
        ),
    ] {
        let error = result
            .err()
            .unwrap_or_else(|| panic!("{entry} accepted an invalid pin"));
        assert_eq!(error.code.as_str(), "CONFIG_INVALID", "{entry}");
    }
}

#[test]
fn topology_a_isolation_is_gated_by_platform_version_and_worker_mode() {
    use xuanling_harness_bridge::adapters::NativeSessionPolicy::*;

    let dir = tempfile::tempdir().expect("directory");
    let program = std::env::current_exe().expect("test executable");
    let raw = serde_json::from_value(serde_json::json!({
        "workspaces": {"test": dir.path()},
        "workers": {
            "isolated-codex": {"kind":"codex", "program":program, "version":"0.171.0", "ignore_user_config":true},
            "new-codex": {"kind":"codex", "program":program, "version":"codex-cli 0.172.0", "ignore_user_config":true},
            "latest-codex": {"kind":"codex", "program":program, "version":"codex-cli 0.173.0", "ignore_user_config":true},
            "unverified-codex": {"kind":"codex", "program":program, "version":"0.173.1", "ignore_user_config":true},
            "ambient-codex": {"kind":"codex", "program":program, "version":"0.171.0"},
            "old-codex": {"kind":"codex", "program":program, "version":"0.165.0", "ignore_user_config":true},
            "seek": {"kind":"dsh", "program":program, "version":"v0.4.0-rc.1"},
            "legacy-seek": {"kind":"dsh", "program":program, "version":"0.2.2-rc.5"},
            "unverified-seek": {"kind":"dsh", "program":program, "version":"0.4.0-rc.2"},
            "z": {"kind":"zcode", "runner":program, "script":program, "version":"0.18.0", "mode":"plan"},
            "new-z": {"kind":"zcode", "runner":program, "script":program, "version":"v0.18.3", "mode":"plan"},
            "unverified-z": {"kind":"zcode", "runner":program, "script":program, "version":"0.18.2", "mode":"plan"},
            "review": {"kind":"claude", "program":program, "version":"2.1.311 (Claude Code)"}
        }
    })).unwrap();
    let registry = Registry::new(Arc::new(RuntimeConfig::from_config(raw).unwrap()));
    let verified = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let resume = if verified {
        IsolatedTemporary
    } else {
        Unsupported
    };
    for (id, version, single, multi) in [
        ("isolated-codex", "0.171.0", Disabled, resume),
        ("new-codex", "0.172.0", Disabled, resume),
        ("latest-codex", "0.173.0", Disabled, resume),
        ("unverified-codex", "0.173.1", Disabled, Unsupported),
        ("ambient-codex", "0.171.0", Disabled, Unsupported),
        ("old-codex", "0.165.0", Disabled, Unsupported),
        (
            "seek",
            "0.4.0-rc.1",
            if verified { Disabled } else { Unsupported },
            resume,
        ),
        ("z", "0.18.0", resume, resume),
        ("new-z", "0.18.3", resume, resume),
        ("unverified-z", "0.18.2", Unsupported, Unsupported),
        ("legacy-seek", "0.2.2-rc.5", Unsupported, Unsupported),
        ("unverified-seek", "0.4.0-rc.2", Unsupported, Unsupported),
        ("review", "2.1.311", Disabled, Unsupported),
    ] {
        let adapter = registry.config.adapter(id).unwrap();
        assert_eq!(adapter.version(), version, "{id}");
        if id == "legacy-seek" {
            assert!(
                !adapter.compatible(),
                "0.2 must not be admitted by the new floor"
            );
        }
        assert_eq!(adapter.session_policy(false), single, "{id} single turn");
        assert_eq!(adapter.session_policy(true), multi, "{id} continuation");
    }
    let rejected = registry
        .submit_mode(
            SubmitInput {
                instance_id: registry.instance_id().to_owned(),
                request_id: "claude-follow-up".to_owned(),
                adapter: "review".to_owned(),
                workspace_id: "test".to_owned(),
                prompt: Some("Return the final answer".to_owned()),
                task_file: None,
                save_result: false,
                deadline_at: None,
                deadline_ms: None,
            },
            true,
        )
        .unwrap_err();
    assert_eq!(rejected.code.as_str(), "INVALID_REQUEST");
    assert_eq!(registry.active_jobs(), 0);
    assert_eq!(registry.retained_jobs(), 0);
}
