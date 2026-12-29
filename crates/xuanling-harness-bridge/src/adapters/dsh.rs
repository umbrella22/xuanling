//! DeepSeek Harness headless adapter.
//!
//! Verified invocation: `dsh --profile headless --json -` with the task on
//! stdin. The JSON projection writes `session`, `status`, `text`/`thinking`,
//! `tool_call`/`tool_result`, `final`, and run-level `error` events.
//! The supported headless version runs from a private DSH home and patch.
//!
//! According to the installed headless runner, a failed turn still ends with a
//! `final` event (often empty) and exit code 1; the `turn_end` reason is the
//! authoritative failure signal. Success requires exit 0, a completed turn_end,
//! a matching completed final for the same Session, text and no run-level error.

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
use crate::config::DshConfig;
use crate::error::{BridgeError, ErrorCode};
use crate::redact::Redactor;
use crate::session::NativeSessionId;
use crate::task::FrozenTask;

const MINIMUM_VERSION: (u64, u64, u64) = (0, 4, 0);
const NON_INTERACTIVE_PROFILE: &str = "headless";

struct TurnEnd {
    kind: String,
    code: Option<String>,
    message: Option<String>,
}

#[derive(Debug)]
pub struct DshAdapter {
    program: PathBuf,
    version: String,
    compatible: bool,
}

impl DshAdapter {
    pub fn new(config: &DshConfig) -> Result<Self, BridgeError> {
        require_absolute_file(&config.program, "dsh program")?;
        let version = super::resolved_version(config.version.as_deref())?;
        let compatible = ensure_supported(version, MINIMUM_VERSION)?;
        if config.profile != NON_INTERACTIVE_PROFILE {
            return Err(BridgeError::config(format!(
                "dsh profile must be {NON_INTERACTIVE_PROFILE} for non-interactive execution"
            )));
        }
        Ok(Self {
            program: config.program.clone(),
            version: version.to_string(),
            compatible,
        })
    }
}

impl Adapter for DshAdapter {
    fn id(&self) -> &'static str {
        "dsh"
    }

    fn version(&self) -> &str {
        &self.version
    }

    fn minimum_version(&self) -> &'static str {
        "0.4.0-rc.1"
    }

    fn compatible(&self) -> bool {
        self.compatible
    }

    fn capabilities(&self) -> AdapterCapabilities {
        AdapterCapabilities {
            native_session_persistence_disabled: self.session_policy(false)
                == NativeSessionPolicy::Disabled,
            non_interactive: true,
            needs_input: true,
        }
    }

    fn has_continuation_entry(&self) -> bool {
        true
    }

    fn session_policy(&self, continuable: bool) -> NativeSessionPolicy {
        if !super::isolation_verified(self.id(), &self.version) {
            NativeSessionPolicy::Unsupported
        } else if continuable {
            NativeSessionPolicy::IsolatedTemporary
        } else {
            NativeSessionPolicy::Disabled
        }
    }

    fn needs_scratch(&self, _continuable: bool) -> bool {
        // Even with transcript persistence disabled, DSH bootstraps its profile
        // and may unpack a native addon into its temp directory.
        true
    }

    fn plan(&self, task: &FrozenTask) -> Result<CommandPlan, BridgeError> {
        self.plan_turn(
            task,
            &TurnContext {
                continuable: false,
                resume_id: None,
                scratch_dir: None,
            },
        )
    }

    fn plan_turn(
        &self,
        task: &FrozenTask,
        turn: &TurnContext<'_>,
    ) -> Result<CommandPlan, BridgeError> {
        require_session_policy(self, turn.continuable)?;
        let scratch = turn.scratch()?;
        let mut env = private_worker_env(scratch)?;
        env.insert(
            "DSH_HOME".to_owned(),
            worker_path(&scratch.join("dsh-home"))?,
        );
        env.insert("DSH_TELEMETRY_MODE".to_owned(), "DISABLED".to_owned());
        let patch_path = scratch.join("dsh-patch.yml");
        let patch = if turn.continuable {
            // A JSON string literal is also a YAML double-quoted scalar.
            let root = serde_json::to_string(&worker_path(&scratch.join("dsh-sessions"))?)
                .map_err(|_| BridgeError::internal("could not encode DSH session root"))?;
            format!("- id: session-persistence-jsonl\n  config:\n    root: {root}\n")
        } else {
            concat!(
                "- id: session-persistence-jsonl\n  disabled: true\n",
                "- id: session-query-sqlite\n  disabled: true\n",
                "- id: session-search-sqlite\n  disabled: true\n",
                "- id: session-projection-cache\n  disabled: true\n",
                // These consumers require sessionPersistence in 0.4.
                "- id: session-checkpoint-policy\n  disabled: true\n",
                "- id: tool-agent-team\n  disabled: true\n",
                "- id: agent-team\n  disabled: true\n",
            )
            .to_owned()
        };
        write_patch(scratch, &patch_path, patch.as_bytes())?;
        let mut args = vec![
            "--profile".to_owned(),
            NON_INTERACTIVE_PROFILE.to_owned(),
            "--patch".to_owned(),
            worker_path(&patch_path)?,
        ];
        if let Some(id) = turn.resume_id {
            args.extend(["--session-id".to_owned(), id.as_str().to_owned()]);
        }
        args.extend(["--json".to_owned(), "-".to_owned()]);
        Ok(CommandPlan {
            program: self.program.clone(),
            args,
            stdin: task.prompt.as_bytes().to_vec(),
            cwd: task.workspace_root.clone(),
            env,
        })
    }

    fn collector(&self, limits: Limits) -> Box<dyn Collector> {
        Box::new(DshCollector::new(limits))
    }

    fn collector_for_turn(&self, limits: Limits, continuable: bool) -> Box<dyn Collector> {
        let mut collector = DshCollector::new(limits);
        collector.answerable_questions = continuable;
        Box::new(collector)
    }
}

fn write_patch(
    scratch: &std::path::Path,
    path: &std::path::Path,
    bytes: &[u8],
) -> Result<(), BridgeError> {
    use std::io::Write;
    let error = |_| BridgeError::new(ErrorCode::SpawnFailed, "could not write private DSH patch");
    let mut patch = tempfile::NamedTempFile::new_in(scratch).map_err(error)?;
    patch.write_all(bytes).map_err(error)?;
    patch
        .persist(path)
        .map_err(|failure| error(failure.error))?;
    Ok(())
}

pub struct DshCollector {
    limits: Limits,
    answerable_questions: bool,
    framer: LineFramer,
    events: DshEvents,
    stderr: TailBuffer,
}

#[derive(Default)]
struct DshEvents {
    turn_end: Option<TurnEnd>,
    final_text: Option<String>,
    final_invalid: bool,
    error_event: Option<String>,
    invalid_events: usize,
    session_id: Option<NativeSessionId>,
    session_invalid: bool,
    usage: Option<NativeUsage>,
    seen: u64,
    steps: u64,
}

impl DshCollector {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            answerable_questions: false,
            framer: LineFramer::new(limits.max_protocol_line_bytes),
            events: DshEvents::default(),
            stderr: TailBuffer::new(limits.max_diagnostic_bytes),
        }
    }
}

impl Collector for DshCollector {
    fn on_stdout(&mut self, chunk: &[u8]) {
        self.framer.push(chunk, |line| self.events.handle(line));
    }

    fn on_stderr(&mut self, chunk: &[u8]) {
        self.stderr.push(chunk);
    }

    fn protocol_events_seen(&self) -> Option<u64> {
        Some(self.events.seen)
    }

    fn steps_completed(&self) -> Option<u64> {
        Some(self.events.steps)
    }

    fn finish_redacted(self: Box<Self>, exit_code: Option<i32>, redactor: &Redactor) -> Collected {
        let Self {
            mut framer,
            mut events,
            answerable_questions,
            stderr,
            limits,
        } = *self;
        framer.finish(|line| events.handle(line));
        let protocol_incomplete = framer.overflow || events.invalid_events > 0;
        let DshEvents {
            turn_end,
            final_text,
            final_invalid,
            error_event,
            session_id,
            session_invalid,
            usage,
            ..
        } = events;
        if session_invalid {
            return Collected::invalid_native_session();
        }
        let mut continuation = session_id.clone().map(|session_id| Continuation {
            session_id,
            answerable: false,
        });
        let private_redactor = session_id
            .as_ref()
            .map(|id| redactor.with_secret(id.as_str()));
        let redactor = private_redactor.as_ref().unwrap_or(redactor);
        let stderr_hint = stderr.failure_hint();
        let (diagnostic, mut redacted) = stderr.redacted_text(redactor);
        let exit = exit_code.unwrap_or(-1);

        if let Some(mut text) = error_event {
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
                usage: None,
            };
        }

        let Some(turn_end) = turn_end else {
            if exit != 0 {
                let message = diagnostic
                    .clone()
                    .unwrap_or_else(|| format!("worker exited with code {exit}"));
                let code = classify_failure_with_hint(&message, stderr_hint);
                let (message, changed) = bound_diagnostic(&message, &limits, redactor);
                redacted |= changed;
                return Collected {
                    continuation,
                    outcome: RunOutcome::Failed { code, message },
                    final_text,
                    output_complete: false,
                    diagnostic,
                    protocol_incomplete,
                    redacted,
                    usage: None,
                };
            }
            return Collected::stream_incomplete("native turn_end event missing")
                .with_diagnostic(diagnostic)
                .with_redaction(redacted);
        };

        match turn_end.kind.as_str() {
            "completed" => {
                if final_invalid {
                    return Collected::stream_incomplete(
                        "native final reason did not confirm turn_end",
                    );
                }
                if exit != 0 {
                    let mut message = format!("worker exited with code {exit}");
                    append_diagnostic(&mut message, diagnostic.as_deref(), " ");
                    let code = classify_failure_with_hint(&message, stderr_hint);
                    return Collected {
                        continuation,
                        outcome: RunOutcome::Failed { code, message },
                        final_text,
                        output_complete: false,
                        diagnostic,
                        protocol_incomplete,
                        redacted,
                        usage: None,
                    };
                }
                if answerable_questions && protocol_incomplete {
                    return Collected::stream_incomplete("worker protocol stream was incomplete");
                }
                if answerable_questions
                    && let Some(continuation) = &mut continuation
                    && let Some(question) = final_text.as_deref().and_then(answerable_question)
                {
                    continuation.answerable = true;
                    return Collected {
                        continuation: Some(continuation.clone()),
                        outcome: RunOutcome::NeedsInput {
                            message: "worker asked a follow-up question".to_owned(),
                        },
                        final_text: Some(question),
                        output_complete: true,
                        diagnostic,
                        protocol_incomplete,
                        redacted,
                        usage,
                    };
                }
                match final_text {
                    Some(text) if !text.trim().is_empty() => Collected {
                        continuation,
                        outcome: RunOutcome::Completed,
                        final_text: Some(text),
                        output_complete: !protocol_incomplete,
                        diagnostic,
                        protocol_incomplete,
                        redacted,
                        usage,
                    },
                    _ => Collected::stream_incomplete("native final event is empty")
                        .with_diagnostic(diagnostic)
                        .with_redaction(redacted),
                }
            }
            "blocked" => Collected {
                continuation,
                outcome: RunOutcome::NeedsInput {
                    message: "worker turn was blocked awaiting input or approval".to_string(),
                },
                final_text,
                output_complete: false,
                diagnostic,
                protocol_incomplete,
                redacted,
                usage: None,
            },
            kind => {
                let native = match (&turn_end.code, &turn_end.message) {
                    (Some(code), Some(message)) => format!("{code}: {message}"),
                    (Some(code), None) => code.clone(),
                    (None, Some(message)) => message.clone(),
                    (None, None) => format!("native turn ended with reason {kind}"),
                };
                let mut text = native;
                append_diagnostic(&mut text, diagnostic.as_deref(), " | ");
                let code = if kind == "error" {
                    classify_failure_with_hint(&text, stderr_hint)
                } else {
                    ErrorCode::WorkerFailed
                };
                let (message, changed) = bound_diagnostic(&text, &limits, redactor);
                redacted |= changed;
                Collected {
                    continuation,
                    outcome: RunOutcome::Failed { code, message },
                    final_text,
                    output_complete: false,
                    diagnostic,
                    protocol_incomplete,
                    redacted,
                    usage: None,
                }
            }
        }
    }
}

/// Headless DSH projects ordinary final text and a generic blocked reason.
/// A controller can ask for this exact envelope to request another user turn.
/// Native blocked/approval outcomes never enter this parser.
fn answerable_question(text: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Question {
        #[serde(rename = "type")]
        kind: String,
        question: String,
    }
    let question: Question = serde_json::from_str(text).ok()?;
    (question.kind == "harness_bridge.question" && !question.question.trim().is_empty())
        .then_some(question.question)
}

impl DshEvents {
    fn handle(&mut self, line: &[u8]) {
        let value: Value = match serde_json::from_slice(line) {
            Ok(value) => value,
            Err(_) => {
                self.invalid_events = self.invalid_events.saturating_add(1);
                return;
            }
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return;
        };
        self.seen = self.seen.saturating_add(1);
        match kind {
            "session" => {
                let id = value
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(NativeSessionId::parse);
                if id.is_none()
                    || self
                        .session_id
                        .as_ref()
                        .is_some_and(|existing| Some(existing) != id.as_ref())
                {
                    self.session_invalid = true;
                } else {
                    self.session_id = id;
                }
            }
            "status" => {
                match value.get("phase").and_then(Value::as_str) {
                    Some("step_end") => {
                        let next = value.get("usage").and_then(NativeUsage::from_camel_case);
                        self.usage = if self.steps == 0 {
                            next
                        } else {
                            self.usage
                                .zip(next)
                                .and_then(|(total, next)| total.checked_sum(next))
                        };
                        self.steps = self.steps.saturating_add(1);
                        return;
                    }
                    Some("turn_end") => {}
                    _ => return,
                }
                let Some(reason) = value.get("reason") else {
                    return;
                };
                let kind = reason
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let error = reason.get("error");
                self.turn_end = Some(TurnEnd {
                    kind,
                    code: error
                        .and_then(|error| error.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    message: error
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_string),
                });
            }
            "final" => {
                // The untruncated 0.4 terminal event binds the text to the native
                // Session and durable reason. A status line alone cannot seal it.
                let id = value.get("sessionId").and_then(Value::as_str);
                if self
                    .session_id
                    .as_ref()
                    .is_none_or(|prior| Some(prior.as_str()) != id)
                {
                    self.session_invalid = true;
                }
                let reason = value.pointer("/reason/kind").and_then(Value::as_str);
                self.final_invalid |= self.final_text.is_some()
                    || reason != Some("completed")
                    || self
                        .turn_end
                        .as_ref()
                        .is_none_or(|turn| turn.kind != "completed");
                if let Some(text) = value.get("text").and_then(Value::as_str) {
                    self.final_text = Some(text.to_string());
                }
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("dsh reported an error")
                    .to_string();
                self.error_event = Some(message);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_counts_framed_envelopes_not_stderr_chunks_or_usage() {
        let mut collector = DshCollector::new(Limits {
            max_final_bytes: 1024,
            max_diagnostic_bytes: 64,
            max_protocol_line_bytes: 64,
            max_protocol_bytes: 1024,
        });
        collector.on_stderr(br#"{"type":"status","phase":"step_end"}"#);
        collector.on_stdout(b"not JSON\n{}\n{\"type\":12}\n");
        collector.on_stdout(&[b'x'; 65]);
        collector.on_stdout(b"\n{\"type\":\"sta");
        assert_eq!(
            (
                collector.protocol_events_seen(),
                collector.steps_completed()
            ),
            (Some(0), Some(0))
        );
        collector.on_stdout(b"tus\",\"phase\":\"step_end\"}\n{\"type\":\"text\"}\n");
        assert_eq!(
            (
                collector.protocol_events_seen(),
                collector.steps_completed()
            ),
            (Some(2), Some(1))
        );
    }

    fn collect(stdout: &str, exit: i32) -> Collected {
        let mut collector = DshCollector::new(Limits {
            max_final_bytes: 1 << 20,
            max_diagnostic_bytes: 4096,
            max_protocol_line_bytes: 1 << 20,
            max_protocol_bytes: 1 << 20,
        });
        collector.on_stdout(stdout.as_bytes());
        Box::new(collector).finish(Some(exit))
    }

    #[test]
    fn final_must_confirm_the_same_session_and_successful_turn() {
        let opening = concat!(
            r#"{"type":"session","sessionId":"session-one"}"#,
            "\n",
            r#"{"type":"status","phase":"turn_end","reason":{"kind":"completed"}}"#,
            "\n"
        );
        for last in [
            r#"{"type":"final","sessionId":"session-other","reason":{"kind":"completed"},"text":"OK"}"#,
            r#"{"type":"final","sessionId":"session-one","reason":{"kind":"error"},"text":"OK"}"#,
            r#"{"type":"final","sessionId":"session-one","reason":null,"text":"OK"}"#,
            r#"{"type":"final","text":"OK"}"#,
        ] {
            let output = collect(&format!("{opening}{last}\n"), 0);
            assert!(matches!(output.outcome, RunOutcome::Failed { .. }));
            assert!(!output.output_complete);
        }
    }

    #[test]
    fn completed_turn_returns_final_text() {
        let fixture = concat!(
            r#"{"type":"session","sessionId":"s","cwd":"/tmp"}"#,
            "\n",
            r#"{"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"completed"}}"#,
            "\n",
            r#"{"type":"final","sessionId":"s","reason":{"kind":"completed"},"text":"OK"}"#,
            "\n"
        );
        let collected = collect(fixture, 0);
        assert!(matches!(collected.outcome, RunOutcome::Completed));
        assert_eq!(collected.final_text.as_deref(), Some("OK"));
    }

    #[test]
    fn error_reason_with_exit_zero_is_not_success() {
        let fixture = concat!(
            r#"{"type":"session","sessionId":"s"}"#,
            "\n",
            r#"{"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"error","error":{"code":"MISSING_CREDENTIAL","message":"no API key"}}}"#,
            "\n",
            r#"{"type":"final","sessionId":"s","reason":{"kind":"error"},"text":""}"#,
            "\n"
        );
        let collected = collect(fixture, 0);
        assert!(matches!(
            collected.outcome,
            RunOutcome::Failed {
                code: ErrorCode::AuthRequired,
                ..
            }
        ));
    }

    #[test]
    fn blocked_turn_needs_input() {
        let fixture = concat!(
            r#"{"type":"session","sessionId":"s"}"#,
            "\n",
            r#"{"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"blocked"}}"#,
            "\n",
            r#"{"type":"final","sessionId":"s","reason":{"kind":"blocked"},"text":""}"#,
            "\n"
        );
        let collected = collect(fixture, 0);
        assert!(matches!(collected.outcome, RunOutcome::NeedsInput { .. }));
    }

    #[test]
    fn empty_final_on_completed_turn_is_incomplete() {
        let fixture = concat!(
            r#"{"type":"session","sessionId":"s"}"#,
            "\n",
            r#"{"type":"status","phase":"turn_end","turn":1,"reason":{"kind":"completed"}}"#,
            "\n",
            r#"{"type":"final","sessionId":"s","reason":{"kind":"completed"},"text":""}"#,
            "\n"
        );
        let collected = collect(fixture, 0);
        assert!(matches!(
            collected.outcome,
            RunOutcome::Failed {
                code: ErrorCode::StreamIncomplete,
                ..
            }
        ));
    }

    #[test]
    fn completed_question_and_native_blocked_are_distinct() {
        let limits = Limits {
            max_final_bytes: 4096,
            max_diagnostic_bytes: 1024,
            max_protocol_line_bytes: 4096,
            max_protocol_bytes: 4096,
        };
        for (reason, exit, expected) in [("completed", 0, true), ("blocked", 1, false)] {
            let mut collector = DshCollector::new(limits);
            collector.answerable_questions = true;
            for event in [
                serde_json::json!({"type":"session","sessionId":"session-fixture"}),
                serde_json::json!({"type":"status","phase":"turn_end","reason":{"kind":reason}}),
                serde_json::json!({"type":"final","sessionId":"session-fixture","reason":{"kind":reason},"text":"{\"type\":\"harness_bridge.question\",\"question\":\"Which target?\"}"}),
            ] {
                collector.on_stdout(format!("{event}\n").as_bytes());
            }
            let collected = Box::new(collector).finish(Some(exit));
            assert!(matches!(collected.outcome, RunOutcome::NeedsInput { .. }));
            assert_eq!(
                collected.continuation.is_some_and(|state| state.answerable),
                expected
            );
            if expected {
                assert_eq!(collected.final_text.as_deref(), Some("Which target?"));
            }
        }
    }

    #[test]
    fn rejects_non_headless_profile() {
        let temp = tempfile::tempdir().expect("temp dir");
        let program = temp.path().join("dsh");
        std::fs::write(&program, b"#!/bin/sh\n").expect("write program");
        let config = DshConfig {
            program,
            version: Some("0.4.0-rc.1".to_string()),
            profile: "web".to_string(),
        };
        let error = DshAdapter::new(&config).expect_err("web profile must be rejected");
        assert_eq!(error.code, ErrorCode::ConfigInvalid);
    }
}
