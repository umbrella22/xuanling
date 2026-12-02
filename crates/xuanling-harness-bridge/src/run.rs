//! Blocking one-shot CLI runner (`harness-bridge run`).
//!
//! Runs a single non-continuable turn through the production supervisor with no
//! default task deadline, confirms process-tree cleanup, and prints the
//! `FinalResult` JSON (or raw answer text) on exit.

use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, ValueEnum};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::config::RuntimeConfig;
use crate::error::BridgeError;
use crate::jobs::{FinalResult, Registry, TerminalStatus, WaitOutcome};
use crate::supervisor;
use crate::task::SubmitInput;

/// Output representation for `harness-bridge run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Text,
}

/// Command-line arguments for `harness-bridge run`.
#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("input").required(true).multiple(false)))]
pub struct RunArgs {
    /// Trusted bridge configuration (JSON).
    #[arg(long, value_name = "PATH")]
    pub config: PathBuf,
    /// Configured worker ID (from `workers` or `adapters`).
    #[arg(long, alias = "adapter", value_name = "ID")]
    pub worker: String,
    /// Configured workspace ID. Optional when the config defines exactly one workspace.
    #[arg(long, alias = "workspace-id", value_name = "ID")]
    pub workspace: Option<String>,
    /// Inline task prompt. Mutually exclusive with --task-file and --prompt-stdin.
    #[arg(long, group = "input", value_name = "TEXT")]
    pub prompt: Option<String>,
    /// Task file resolved under the selected workspace root.
    #[arg(long, group = "input", value_name = "PATH")]
    pub task_file: Option<String>,
    /// Read the task prompt from stdin (bounded by max_prompt_bytes).
    #[arg(long, group = "input")]
    pub prompt_stdin: bool,
    /// Publish one terminal Markdown report to results_dir.
    #[arg(long)]
    pub save_result: bool,
    /// Explicit RFC3339 task deadline in the future. There is no default deadline.
    #[arg(long, value_name = "RFC3339")]
    pub deadline_at: Option<String>,
    /// Explicit positive millisecond deadline from task acceptance.
    #[arg(long, value_name = "MS")]
    pub deadline_ms: Option<u64>,
    /// Optional request identifier for the single-turn submission.
    #[arg(long, value_name = "ID")]
    pub request_id: Option<String>,
    /// Stdout format (`json` prints FinalResult; `text` prints only worker_final_output on success).
    #[arg(long, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,
}

/// Execute one single-turn job until terminal settlement or `cancel_signal`.
pub async fn execute(args: RunArgs, cancel_signal: impl Future<Output = ()>) -> u8 {
    let config = match RuntimeConfig::load(Some(&args.config)).await {
        Ok(config) => config,
        Err(error) => {
            emit_stderr_error(&error);
            return 2;
        }
    };

    let (prompt, task_file) = if args.prompt_stdin {
        match read_stdin_prompt(config.max_prompt_bytes).await {
            Ok(text) => (Some(text), None),
            Err(error) => {
                emit_stderr_error(&error);
                return 2;
            }
        }
    } else {
        (args.prompt, args.task_file)
    };

    let workspace_id = match resolve_workspace(args.workspace, &config) {
        Ok(id) => id,
        Err(error) => {
            emit_stderr_error(&error);
            return 2;
        }
    };

    let registry = Arc::new(Registry::new(Arc::new(config)));
    let request_id = args
        .request_id
        .unwrap_or_else(|| format!("cli-{}", Uuid::new_v4().simple()));
    let submit = SubmitInput {
        instance_id: registry.instance_id().to_string(),
        request_id,
        adapter: args.worker,
        workspace_id,
        prompt,
        task_file,
        save_result: args.save_result,
        deadline_at: args.deadline_at,
        deadline_ms: args.deadline_ms,
    };

    let outcome = match registry.submit_mode(submit, false) {
        Ok(outcome) => outcome,
        Err(error) => {
            emit_stderr_error(&error);
            registry.shutdown().await;
            return 2;
        }
    };

    let job = outcome.job;
    let job_id = job.id.clone();
    let Some(adapter) = registry.config.adapter(&job.task.adapter) else {
        emit_stderr_error(&BridgeError::internal("accepted adapter disappeared"));
        registry.shutdown().await;
        return 1;
    };
    tokio::spawn(supervisor::run(
        registry.clone(),
        job,
        adapter,
        registry.config.redactor.clone(),
    ));

    let result = tokio::select! {
        waited = registry.wait(&job_id, None) => {
            match waited {
                Ok(WaitOutcome::Final(result)) => result,
                Ok(_) => {
                    emit_stderr_error(&BridgeError::internal("single-turn run did not reach a final state"));
                    registry.shutdown().await;
                    return 1;
                }
                Err(error) => {
                    emit_stderr_error(&error);
                    registry.shutdown().await;
                    return 1;
                }
            }
        }
        _ = cancel_signal => {
            match registry.cancel(&job_id).await {
                Ok(result) => result,
                Err(error) => {
                    emit_stderr_error(&error);
                    registry.shutdown().await;
                    return 1;
                }
            }
        }
    };

    registry.shutdown().await;
    emit_final_output(args.output, &result)
}

async fn read_stdin_prompt(max_prompt_bytes: usize) -> Result<String, BridgeError> {
    let limit = u64::try_from(max_prompt_bytes)
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1);
    let mut bytes = Vec::new();
    tokio::io::stdin()
        .take(limit)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| {
            BridgeError::invalid_request(format!("failed to read stdin prompt: {error}"))
        })?;
    if bytes.len() > max_prompt_bytes {
        return Err(BridgeError::invalid_request(format!(
            "stdin prompt exceeds max_prompt_bytes ({max_prompt_bytes})"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| BridgeError::invalid_request("stdin prompt is not valid UTF-8"))
}

fn resolve_workspace(
    requested: Option<String>,
    config: &RuntimeConfig,
) -> Result<String, BridgeError> {
    if let Some(id) = requested {
        return Ok(id);
    }
    if config.workspaces.len() == 1
        && let Some(only) = config.workspaces.keys().next()
    {
        return Ok(only.clone());
    }
    Err(BridgeError::invalid_request(
        "workspace is required when config does not define a single workspace",
    ))
}

fn emit_final_output(format: OutputFormat, result: &FinalResult) -> u8 {
    let ok = result.status == TerminalStatus::Completed
        && result.cleanup.confirmed
        && result.delivery_error.is_none()
        && result.report_error.is_none();

    match format {
        OutputFormat::Json => match serde_json::to_string_pretty(result) {
            Ok(json) => {
                println!("{json}");
                u8::from(!ok)
            }
            Err(error) => {
                emit_stderr_error(&BridgeError::internal(format!(
                    "serialize FinalResult: {error}"
                )));
                1
            }
        },
        OutputFormat::Text => {
            if ok {
                let text = result.worker_final_output.as_deref().unwrap_or("");
                if !text.is_empty() {
                    let mut stdout = std::io::stdout().lock();
                    let _ = stdout.write_all(text.as_bytes());
                    if !text.ends_with('\n') {
                        let _ = stdout.write_all(b"\n");
                    }
                    let _ = stdout.flush();
                }
                if !result.output_complete {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "warning": "output_complete is false",
                            "redacted": result.redacted
                        })
                    );
                }
                0
            } else {
                match serde_json::to_string(result) {
                    Ok(json) => eprintln!("{json}"),
                    Err(error) => emit_stderr_error(&BridgeError::internal(format!(
                        "serialize FinalResult: {error}"
                    ))),
                }
                1
            }
        }
    }
}

fn emit_stderr_error(error: &BridgeError) {
    match serde_json::to_string(error) {
        Ok(json) => eprintln!("{json}"),
        Err(_) => eprintln!("{error}"),
    }
}
