//! Codex CLI adapter.
//!
//! Verified invocation (codex-cli 0.165.0-alpha.1.2):
//! `codex exec --json --ephemeral -s read-only --skip-git-repo-check -` with the task on
//! stdin. Success requires a `turn.completed` event, an `agent_message` item
//! and exit 0. `turn.failed` is a native failure even when a partial answer was
//! printed.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

use crate::adapters::{
    Adapter, AdapterCapabilities, CommandPlan, NativeSessionPolicy, TurnContext, ensure_supported,
    private_worker_env, require_absolute_file, require_session_policy, worker_path,
};
use crate::collector::{
    Collected, Collector, Continuation, Limits, LineFramer, NativeUsage, RunOutcome, TailBuffer,
    append_diagnostic, bound_diagnostic, classify_failure_with_hint,
};
use crate::config::{CodexConfig, CodexReasoningEffort};
use crate::error::{BridgeError, ErrorCode};
use crate::redact::Redactor;
use crate::session::NativeSessionId;
use crate::task::FrozenTask;

const MINIMUM_VERSION: (u64, u64, u64) = (0, 160, 0);

#[derive(Debug)]
pub struct CodexAdapter {
    program: PathBuf,
    version: String,
    compatible: bool,
    sandbox: String,
    skip_git_repo_check: bool,
    model: Option<String>,
    api_base_url: Option<String>,
    api_key_env: Option<String>,
    model_catalog_json: Option<String>,
    reasoning_effort: Option<CodexReasoningEffort>,
    profile: Option<String>,
    ignore_user_config: bool,
}

impl CodexAdapter {
    pub fn new(config: &CodexConfig) -> Result<Self, BridgeError> {
        require_absolute_file(&config.program, "codex program")?;
        let version = super::resolved_version(config.version.as_deref())?;
        let compatible = ensure_supported(version, MINIMUM_VERSION)?;
        match config.sandbox.as_str() {
            "read-only" | "workspace-write" | "danger-full-access" => {}
            other => {
                return Err(BridgeError::config(format!(
                    "codex sandbox must be read-only, workspace-write or danger-full-access: {other}"
                )));
            }
        }
        if config.profile.as_deref().is_some_and(|profile| {
            profile.is_empty()
                || !profile
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
        }) {
            return Err(BridgeError::config(
                "codex profile must use ASCII letters, digits, '-' or '_'",
            ));
        }
        if config.ignore_user_config && config.profile.is_some() {
            return Err(BridgeError::config(
                "codex profile and ignore_user_config are mutually exclusive",
            ));
        }
        if let Some(env_key) = &config.api_key_env {
            let valid = !env_key.is_empty()
                && env_key.bytes().enumerate().all(|(idx, ch)| {
                    ch.is_ascii_alphabetic() || ch == b'_' || (idx > 0 && ch.is_ascii_digit())
                });
            if !valid {
                return Err(BridgeError::config(
                    "codex api_key_env must be a valid ASCII environment variable name",
                ));
            }
            if config.api_base_url.is_none() {
                return Err(BridgeError::config(
                    "codex api_key_env requires api_base_url",
                ));
            }
            if config.profile.is_some() {
                return Err(BridgeError::config(
                    "codex profile and api_key_env are mutually exclusive",
                ));
            }
        }
        let model_catalog_json = config
            .model_catalog_json
            .as_deref()
            .map(|path| {
                require_absolute_file(path, "codex model_catalog_json")?;
                worker_path(path)
            })
            .transpose()?;
        Ok(Self {
            program: config.program.clone(),
            version: version.to_string(),
            compatible,
            sandbox: config.sandbox.clone(),
            skip_git_repo_check: config.skip_git_repo_check,
            model: config.model.clone(),
            api_base_url: config.api_base_url.clone(),
            api_key_env: config.api_key_env.clone(),
            model_catalog_json,
            reasoning_effort: config.reasoning_effort,
            profile: config.profile.clone(),
            ignore_user_config: config.ignore_user_config,
        })
    }

    fn isolated_mode(&self) -> bool {
        self.ignore_user_config && super::isolation_verified(self.id(), &self.version)
    }
}

impl Adapter for CodexAdapter {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn version(&self) -> &str {
        &self.version
    }

    fn minimum_version(&self) -> &'static str {
        "0.160.0"
    }

    fn compatible(&self) -> bool {
        self.compatible
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            native_session_persistence_disabled: true,
            non_interactive: true,
            needs_input: false,
        }
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn plan(&self, task: &FrozenTask) -> Result<CommandPlan, BridgeError> {
        let mut args = vec![
            "exec".to_string(),
            "--json".to_string(),
            "--ephemeral".to_string(),
            "-s".to_string(),
            self.sandbox.clone(),
        ];
        if self.skip_git_repo_check {
            args.push("--skip-git-repo-check".to_string());
        }
        if let Some(model) = &self.model {
            args.push("-m".to_string());
            args.push(model.clone());
        }
        match (&self.api_base_url, &self.api_key_env) {
            (Some(endpoint), Some(env_key)) => {
                let endpoint = serde_json::to_string(endpoint)
                    .map_err(|_| BridgeError::config("could not encode Codex API base URL"))?;
                let env_key = serde_json::to_string(env_key)
                    .map_err(|_| BridgeError::config("could not encode Codex api_key_env"))?;
                args.extend([
                    "-c".to_owned(),
                    "model_provider=\"bridge_custom\"".to_owned(),
                    "-c".to_owned(),
                    "model_providers.bridge_custom.name=\"bridge_custom\"".to_owned(),
                    "-c".to_owned(),
                    format!("model_providers.bridge_custom.base_url={endpoint}"),
                    "-c".to_owned(),
                    "model_providers.bridge_custom.wire_api=\"responses\"".to_owned(),
                    "-c".to_owned(),
                    format!("model_providers.bridge_custom.env_key={env_key}"),
                ]);
            }
            (Some(endpoint), None) => {
                let endpoint = serde_json::to_string(endpoint)
                    .map_err(|_| BridgeError::config("could not encode Codex API base URL"))?;
                args.extend(["-c".to_owned(), format!("openai_base_url={endpoint}")]);
            }
            (None, _) => {}
        }
        if let Some(catalog) = &self.model_catalog_json {
            let catalog = serde_json::to_string(catalog)
                .map_err(|_| BridgeError::config("could not encode Codex model_catalog_json"))?;
            args.extend(["-c".to_owned(), format!("model_catalog_json={catalog}")]);
        }
        if let Some(effort) = self.reasoning_effort {
            args.extend([
                "-c".to_string(),
                format!("model_reasoning_effort={}", effort.as_str()),
            ]);
        }
        if let Some(profile) = &self.profile {
            args.push(format!("--profile={profile}"));
        }
        if self.ignore_user_config {
            args.push("--ignore-user-config".to_string());
        }
        args.push("-".to_string());
        Ok(CommandPlan {
            program: self.program.clone(),
            args,
            stdin: task.prompt.as_bytes().to_vec(),
            cwd: task.workspace_root.clone(),
            env: BTreeMap::new(),
        })
    }

    fn cumulative_resume_usage(&self) -> bool {
        self.isolated_mode()
    }

    fn has_continuation_entry(&self) -> bool {
        true
    }

    fn session_policy(&self, continuable: bool) -> NativeSessionPolicy {
        if !continuable {
            NativeSessionPolicy::Disabled
        } else if self.isolated_mode() {
            NativeSessionPolicy::IsolatedTemporary
        } else {
            NativeSessionPolicy::Unsupported
        }
    }

    fn needs_scratch(&self, continuable: bool) -> bool {
        continuable || (self.isolated_mode())
    }

    fn plan_turn(
        &self,
        task: &FrozenTask,
        turn: &TurnContext<'_>,
    ) -> Result<CommandPlan, BridgeError> {
        require_session_policy(self, turn.continuable)?;
        let mut plan = self.plan(task)?;
        if !self.needs_scratch(turn.continuable) {
            return Ok(plan);
        }
        let scratch = turn.scratch()?;
        plan.env = private_worker_env(scratch)?;
        let codex_home = scratch.join("codex");
        if turn.resume_id.is_none() {
            std::fs::create_dir(&codex_home).map_err(|_| {
                BridgeError::new(
                    ErrorCode::SpawnFailed,
                    "could not create private Codex home",
                )
            })?;
        }
        plan.env
            .insert("CODEX_HOME".to_owned(), worker_path(&codex_home)?);
        plan.args.pop(); // Add the stdin prompt after any resume arguments.
        plan.args
            .extend(["--disable".to_owned(), "plugins".to_owned()]);
        if turn.continuable {
            plan.args.retain(|arg| arg != "--ephemeral");
        }
        if let Some(id) = turn.resume_id {
            // The resume subcommand has no -s. Resolve the sandbox with the
            // same explicit override on each resume instead of CLI defaults.
            let sandbox = serde_json::to_string(&self.sandbox)
                .map_err(|_| BridgeError::internal("could not encode Codex sandbox"))?;
            let index = plan
                .args
                .iter()
                .position(|arg| arg == "-s")
                .ok_or_else(|| BridgeError::internal("Codex launch plan has no sandbox"))?;
            plan.args.splice(
                index..index + 2,
                ["-c".to_owned(), format!("sandbox_mode={sandbox}")],
            );
            plan.args
                .extend(["resume".to_owned(), id.as_str().to_owned()]);
        }
        plan.args.push("-".to_owned());
        Ok(plan)
    }

    fn collector(&self, limits: Limits) -> Box<dyn Collector> {
        Box::new(CodexCollector::new(limits))
    }
}

pub struct CodexCollector {
    limits: Limits,
    framer: LineFramer,
    events: TurnEvents,
    stderr: TailBuffer,
}

#[derive(Default)]
struct TurnEvents {
    turn_completed: bool,
    failure: Option<String>,
    reconnect: Option<String>,
    final_text: Option<String>,
    usage: Option<NativeUsage>,
    seen: u64,
    invalid_event: bool,
    session_id: Option<NativeSessionId>,
    session_invalid: bool,
}

impl CodexCollector {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            framer: LineFramer::new(limits.max_protocol_line_bytes),
            events: TurnEvents::default(),
            stderr: TailBuffer::new(limits.max_diagnostic_bytes),
        }
    }
}

impl Collector for CodexCollector {
    fn on_stdout(&mut self, chunk: &[u8]) {
        self.framer.push(chunk, |line| self.events.handle(line));
    }

    fn on_stderr(&mut self, chunk: &[u8]) {
        self.stderr.push(chunk);
    }

    fn protocol_events_seen(&self) -> Option<u64> {
        Some(self.events.seen)
    }

    fn finish_redacted(self: Box<Self>, exit_code: Option<i32>, redactor: &Redactor) -> Collected {
        let Self {
            mut framer,
            mut events,
            stderr,
            limits,
        } = *self;
        framer.finish(|line| events.handle(line));
        let TurnEvents {
            turn_completed,
            failure,
            final_text,
            usage,
            invalid_event,
            reconnect,
            session_id,
            session_invalid,
            ..
        } = events;
        if session_invalid {
            return Collected::invalid_native_session();
        }
        let protocol_incomplete = framer.overflow || invalid_event;
        let private_redactor = session_id
            .as_ref()
            .map(|id| redactor.with_secret(id.as_str()));
        let redactor = private_redactor.as_ref().unwrap_or(redactor);
        let exit = exit_code.unwrap_or(-1);
        let failure = failure.or({
            if turn_completed && exit == 0 {
                None
            } else {
                reconnect
            }
        });
        let stderr_hint = stderr.failure_hint();
        let (diagnostic, mut redacted) = stderr.redacted_text(redactor);

        let continuation = session_id.map(|session_id| Continuation {
            session_id,
            answerable: false,
        });

        if let Some(mut text) = failure {
            append_diagnostic(&mut text, diagnostic.as_deref(), " | ");
            let code = classify_failure_with_hint(&text, stderr_hint);
            let (message, changed) = bound_diagnostic(&text, &limits, redactor);
            redacted |= changed;
            return Collected {
                continuation,
                outcome: RunOutcome::Failed { code, message },
                final_text,
                output_complete: false,
                diagnostic,
                protocol_incomplete,
                redacted,
                usage,
            };
        }

        if exit != 0 {
            let mut text = format!("worker exited with code {exit}");
            append_diagnostic(&mut text, diagnostic.as_deref(), " ");
            let code = classify_failure_with_hint(&text, stderr_hint);
            return Collected {
                continuation,
                outcome: RunOutcome::Failed {
                    code,
                    message: text,
                },
                final_text,
                output_complete: false,
                diagnostic,
                protocol_incomplete,
                redacted,
                usage,
            };
        }

        if !turn_completed {
            return Collected::stream_incomplete("native turn.completed event missing")
                .with_diagnostic(diagnostic)
                .with_redaction(redacted);
        }
        match final_text {
            Some(text) => Collected {
                continuation,
                outcome: RunOutcome::Completed,
                final_text: Some(text),
                output_complete: !protocol_incomplete,
                diagnostic,
                protocol_incomplete,
                redacted,
                usage,
            },
            None => Collected {
                usage,
                ..Collected::stream_incomplete("native final agent message missing")
                    .with_diagnostic(diagnostic)
                    .with_redaction(redacted)
            },
        }
    }
}

impl TurnEvents {
    fn handle(&mut self, line: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            self.invalid_event = true;
            return;
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            self.invalid_event = true;
            return;
        };
        self.seen = self.seen.saturating_add(1);
        match kind {
            "thread.started" => {
                let id = value
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .filter(|id| uuid::Uuid::try_parse(id).is_ok())
                    .and_then(NativeSessionId::parse);
                match id {
                    Some(id)
                        if self
                            .session_id
                            .as_ref()
                            .is_none_or(|previous| previous == &id) =>
                    {
                        self.session_id = Some(id)
                    }
                    _ => self.session_invalid = true,
                }
            }
            "turn.completed" => {
                self.turn_completed = true;
                self.usage = value.get("usage").and_then(NativeUsage::from_codex);
            }
            "turn.failed" => {
                let message = value
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("codex turn failed")
                    .to_string();
                self.failure = Some(message);
            }
            "error" => {
                // The installed CLI emits retry notices as error events even
                // when it subsequently completes the same turn.
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error")
                    .to_string();
                if message.starts_with("Reconnecting... ") {
                    self.reconnect = Some(message);
                } else {
                    self.failure = Some(message);
                }
            }
            "item.completed" => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("agent_message")
                    && !matches!(
                        item.get("phase").and_then(Value::as_str),
                        Some("commentary" | "partial_answer")
                    )
                    && let Some(text) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                {
                    self.final_text = Some(text.to_string());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;

    fn run(stdout: &[u8], exit: i32) -> Collected {
        let mut collector = CodexCollector::new(Limits {
            max_final_bytes: 1 << 20,
            max_diagnostic_bytes: 4096,
            max_protocol_line_bytes: 1 << 20,
            max_protocol_bytes: 1 << 20,
        });
        collector.on_stdout(stdout);
        Box::new(collector).finish(Some(exit))
    }

    #[test]
    fn completed_turn_returns_agent_message() {
        let fixture = concat!(
            r#"{"type":"thread.started","thread_id":"00000000-0000-4000-8000-000000000001"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"OK"}}"#,
            "\n",
            r#"{"type":"turn.completed"}"#,
            "\n"
        );
        let collected = run(fixture.as_bytes(), 0);
        assert!(matches!(collected.outcome, RunOutcome::Completed));
        assert_eq!(collected.final_text.as_deref(), Some("OK"));
        assert!(collected.output_complete);
    }

    #[test]
    fn turn_failed_is_never_completed() {
        let fixture = concat!(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"partial"}}"#,
            "\n",
            r#"{"type":"turn.failed","error":{"message":"model unsupported"}}"#,
            "\n"
        );
        let collected = run(fixture.as_bytes(), 0);
        assert!(matches!(
            collected.outcome,
            RunOutcome::Failed {
                code: ErrorCode::WorkerFailed,
                ..
            }
        ));
        assert!(!collected.output_complete);
    }

    #[test]
    fn missing_terminal_event_is_stream_incomplete() {
        let fixture = r#"{"type":"item.completed","item":{"type":"agent_message","text":"OK"}}"#;
        let collected = run(fixture.as_bytes(), 0);
        assert!(matches!(
            collected.outcome,
            RunOutcome::Failed {
                code: ErrorCode::StreamIncomplete,
                ..
            }
        ));
    }

    #[test]
    fn rejects_unknown_sandbox() {
        let temp = tempfile::tempdir().expect("temp dir");
        let program = temp.path().join("codex");
        std::fs::write(&program, b"#!/bin/sh\n").expect("write program");
        let config = CodexConfig {
            program,
            version: Some("0.165.0".to_string()),
            sandbox: "unsafe".to_string(),
            skip_git_repo_check: true,
            api_base_url: None,
            api_key_env: None,
            model_catalog_json: None,
            model: None,
            reasoning_effort: None,
            profile: None,
            ignore_user_config: false,
        };
        let error = CodexAdapter::new(&config).expect_err("unknown sandbox must be rejected");
        assert_eq!(error.code, ErrorCode::ConfigInvalid);
    }

    fn base_codex_config(program: PathBuf) -> CodexConfig {
        CodexConfig {
            program,
            version: Some("0.172.0".to_string()),
            sandbox: "read-only".to_string(),
            skip_git_repo_check: true,
            api_base_url: None,
            api_key_env: None,
            model_catalog_json: None,
            model: None,
            reasoning_effort: None,
            profile: None,
            ignore_user_config: true,
        }
    }

    fn sample_task(workspace: &std::path::Path) -> FrozenTask {
        FrozenTask {
            adapter: "codex".to_string(),
            workspace_id: "test".to_string(),
            workspace_root: workspace.to_path_buf(),
            prompt: "hi".to_string(),
            input_sha256: "00".to_string(),
            task_file: None,
            save_result: false,
            deadline_at: None,
            relative_timeout: None,
            payload_fingerprint: "00".to_string(),
        }
    }

    #[test]
    fn api_key_env_and_model_catalog_emit_custom_provider_argv_across_turns() {
        let temp = tempfile::tempdir().expect("temp dir");
        let program = temp.path().join("codex");
        let catalog = temp.path().join("catalog.json");
        std::fs::write(&program, b"#!/bin/sh\n").expect("write program");
        std::fs::write(&catalog, b"{\"models\":[]}").expect("write catalog");

        let mut config = base_codex_config(program);
        config.model = Some("gpt-6.2-astra".to_string());
        config.api_base_url = Some("http://127.0.0.1:8080/v1".to_string());
        config.api_key_env = Some("BRIDGE_CUSTOM_KEY".to_string());
        config.model_catalog_json = Some(catalog.clone());

        let adapter = CodexAdapter::new(&config).expect("valid custom provider config");
        let task = sample_task(temp.path());
        let scratch = temp.path().join("scratch");
        std::fs::create_dir(&scratch).expect("scratch");
        let turn1 = adapter
            .plan_turn(
                &task,
                &TurnContext {
                    continuable: true,
                    resume_id: None,
                    scratch_dir: Some(&scratch),
                },
            )
            .expect("turn 1 plan");
        assert!(
            turn1
                .args
                .windows(2)
                .any(|w| w == ["-c", "model_provider=\"bridge_custom\""])
        );
        assert!(turn1.args.windows(2).any(|w| w
            == [
                "-c",
                "model_providers.bridge_custom.base_url=\"http://127.0.0.1:8080/v1\""
            ]));
        assert!(turn1.args.windows(2).any(|w| w
            == [
                "-c",
                "model_providers.bridge_custom.env_key=\"BRIDGE_CUSTOM_KEY\""
            ]));
        let catalog_arg = format!(
            "model_catalog_json={}",
            serde_json::to_string(catalog.to_str().unwrap()).unwrap()
        );
        assert!(
            turn1
                .args
                .windows(2)
                .any(|w| w == ["-c", catalog_arg.as_str()])
        );
        assert!(!turn1.args.iter().any(|a| a.starts_with("openai_base_url=")));
        assert!(!turn1.env.contains_key("BRIDGE_CUSTOM_KEY"));

        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            let resume_id = NativeSessionId::parse("00000000-0000-4000-8000-000000000001").unwrap();
            let turn2 = adapter
                .plan_turn(
                    &task,
                    &TurnContext {
                        continuable: true,
                        resume_id: Some(&resume_id),
                        scratch_dir: Some(&scratch),
                    },
                )
                .expect("turn 2 plan");
            assert!(
                turn2
                    .args
                    .windows(2)
                    .any(|w| w == ["-c", "model_provider=\"bridge_custom\""])
            );
            assert!(
                turn2
                    .args
                    .windows(2)
                    .any(|w| w == ["-c", catalog_arg.as_str()])
            );
            assert!(
                turn2
                    .args
                    .windows(2)
                    .any(|w| w == ["resume", "00000000-0000-4000-8000-000000000001"])
            );
        }

        // Backward compatibility: api_base_url without api_key_env still uses openai_base_url.
        let mut legacy = base_codex_config(temp.path().join("codex"));
        legacy.api_base_url = Some("http://127.0.0.1:8080/v1".to_string());
        let legacy_adapter = CodexAdapter::new(&legacy).expect("legacy api_base_url");
        let legacy_plan = legacy_adapter.plan(&task).expect("legacy plan");
        assert!(
            legacy_plan
                .args
                .iter()
                .any(|a| a == "openai_base_url=\"http://127.0.0.1:8080/v1\"")
        );
    }

    #[test]
    fn invalid_custom_provider_or_catalog_fields_are_rejected() {
        let temp = tempfile::tempdir().expect("temp dir");
        let program = temp.path().join("codex");
        let catalog = temp.path().join("catalog.json");
        std::fs::write(&program, b"#!/bin/sh\n").expect("write program");
        std::fs::write(&catalog, b"{}").expect("write catalog");

        let mut missing_base = base_codex_config(program.clone());
        missing_base.api_key_env = Some("MY_KEY".to_string());
        assert_eq!(
            CodexAdapter::new(&missing_base).unwrap_err().code,
            ErrorCode::ConfigInvalid
        );

        let mut with_profile = base_codex_config(program.clone());
        with_profile.ignore_user_config = false;
        with_profile.profile = Some("custom".to_string());
        with_profile.api_base_url = Some("http://127.0.0.1:8080/v1".to_string());
        with_profile.api_key_env = Some("MY_KEY".to_string());
        assert_eq!(
            CodexAdapter::new(&with_profile).unwrap_err().code,
            ErrorCode::ConfigInvalid
        );

        for bad_env in ["", "1BAD", "BAD NAME"] {
            let mut bad = base_codex_config(program.clone());
            bad.api_base_url = Some("http://127.0.0.1:8080/v1".to_string());
            bad.api_key_env = Some(bad_env.to_string());
            assert_eq!(
                CodexAdapter::new(&bad).unwrap_err().code,
                ErrorCode::ConfigInvalid,
                "accepted bad env name {bad_env:?}"
            );
        }

        for bad_catalog in [
            PathBuf::from("relative.json"),
            temp.path().join("missing.json"),
        ] {
            let mut bad = base_codex_config(program.clone());
            bad.model_catalog_json = Some(bad_catalog);
            assert_eq!(
                CodexAdapter::new(&bad).unwrap_err().code,
                ErrorCode::ConfigInvalid
            );
        }
    }
}
