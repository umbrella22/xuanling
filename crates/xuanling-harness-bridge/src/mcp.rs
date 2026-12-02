//! Standard MCP tool responses for submission, wait, continuation and settlement.

use std::sync::Arc;

use rmcp::ErrorData as McpError;
use rmcp::RoleServer;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapters::{Adapter, NativeSessionPolicy, require_submission, require_submittable};
use crate::config::LEGACY_WORKER_IDS;
use crate::error::{BridgeError, ErrorCode};
use crate::jobs::{ContinueInput, FinalResult, Registry, SubmitOutcome, TurnSnapshot, WaitOutcome};
use crate::supervisor;
use crate::task::SubmitInput;

/// Version of the tool/result contract carried by responses.
const CONTRACT_VERSION: u32 = 2;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HealthRequest {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubmitRequest {
    /// Current bridge instance id from `harness_health`. A stale id is
    /// rejected with `INSTANCE_CHANGED`.
    pub instance_id: String,
    /// Caller-chosen request identity, scoped to this bridge instance.
    pub request_id: String,
    /// Configured worker ID from `harness_health`.
    pub adapter: String,
    /// Configured workspace id.
    pub workspace_id: String,
    /// Task text. Mutually exclusive with `task_file`.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Task file resolved under the workspace root. Mutually exclusive with
    /// `prompt`.
    #[serde(default)]
    pub task_file: Option<String>,
    /// Publish one final Markdown result after the terminal state.
    #[serde(default)]
    pub save_result: bool,
    /// Suspend after a successful turn and retain its private native session.
    #[serde(default)]
    pub continuable: bool,
    /// Explicit RFC3339 task deadline. There is no default task deadline.
    #[serde(default)]
    pub deadline_at: Option<String>,
    /// Positive milliseconds from acceptance. Mutually exclusive with `deadline_at`.
    #[serde(default)]
    #[schemars(range(min = 1))]
    pub deadline_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitRequest {
    pub job_id: String,
    /// Wait window for this single tool call. Omit to wait until the worker
    /// returns a suspended turn or terminal result. Use a long window below
    /// the host RPC timeout if it cannot keep the call open.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinueRequest {
    pub job_id: String,
    pub request_id: String,
    pub prompt: Option<String>,
    pub task_file: Option<String>,
    pub deadline_at: Option<String>,
    #[schemars(range(min = 1))]
    pub deadline_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FinishRequest {
    pub job_id: String,
    /// Omit the answer from this reply after reading the last turn. Stored
    /// results, report publication and subsequent full replies are unchanged.
    #[serde(default)]
    pub receipt_only: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    pub job_id: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SubmitResponse {
    pub job_id: String,
    pub instance_id: String,
    pub status: String,
    pub accepted: bool,
    pub reused: bool,
    pub turn: u32,
    pub continuable: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WaitResponse {
    /// `pending`, `turn_ready`, `needs_input` or `final`.
    pub state: String,
    pub job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// How long *this* wait call blocked before returning `pending`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Monotonic runtime since the job entered `running`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_elapsed_ms: Option<u64>,
    /// Time since the bridge last observed bytes from the worker, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_age_ms: Option<u64>,
    /// Count of parsed native events when the adapter supplies this metric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_events_seen: Option<u64>,
    /// Count of native DSH step_end envelopes observed in this turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps_completed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<FinalResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_result: Option<TurnSnapshot>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CancelResponse {
    pub job_id: String,
    pub cancelled: bool,
    pub result: FinalResult,
}

impl From<SubmitRequest> for SubmitInput {
    fn from(request: SubmitRequest) -> Self {
        Self {
            instance_id: request.instance_id,
            request_id: request.request_id,
            adapter: request.adapter,
            workspace_id: request.workspace_id,
            prompt: request.prompt,
            task_file: request.task_file,
            save_result: request.save_result,
            deadline_at: request.deadline_at,
            deadline_ms: request.deadline_ms,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AdapterHealth {
    pub native_session_persistence_disabled: bool,
    pub id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub configured: bool,
    pub compatible: bool,
    /// Static eligibility. Busy or a task-specific failure can still block a submission.
    pub submittable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_code: Option<ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Minimum CLI version this build accepts (`None` when not configured).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_version: Option<String>,
    pub non_interactive: bool,
    pub needs_input: bool,
    pub session_policy: NativeSessionPolicy,
    pub continuation_session_policy: NativeSessionPolicy,
    pub continuable: bool,
}

impl AdapterHealth {
    /// Describe one adapter slot; `None` means that slot is not configured.
    fn describe(id: &str, adapter: Option<&dyn Adapter>) -> Self {
        let blocked_code = require_submittable(id, adapter)
            .err()
            .map(|error| error.code);
        match adapter {
            Some(adapter) => {
                let capabilities = adapter.capabilities();
                Self {
                    id: id.to_string(),
                    kind: adapter.id().to_string(),
                    model: adapter.model().map(str::to_string),
                    configured: true,
                    compatible: adapter.compatible(),
                    submittable: blocked_code.is_none(),
                    blocked_code,
                    version: Some(adapter.version().to_string()),
                    minimum_version: Some(adapter.minimum_version().to_string()),
                    non_interactive: capabilities.non_interactive,
                    needs_input: capabilities.needs_input,
                    session_policy: adapter.session_policy(false),
                    continuation_session_policy: adapter.session_policy(true),
                    continuable: require_submission(id, Some(adapter), true).is_ok(),
                    native_session_persistence_disabled: capabilities
                        .native_session_persistence_disabled,
                }
            }
            None => Self {
                id: id.to_string(),
                kind: id.to_string(),
                model: None,
                configured: false,
                compatible: false,
                submittable: false,
                blocked_code,
                version: None,
                minimum_version: None,
                non_interactive: false,
                needs_input: false,
                session_policy: NativeSessionPolicy::Unsupported,
                continuation_session_policy: NativeSessionPolicy::Unsupported,
                continuable: false,
                native_session_persistence_disabled: false,
            },
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthLimits {
    pub max_active_jobs: usize,
    pub max_retained_jobs: usize,
    pub max_final_bytes: usize,
    pub max_protocol_bytes: usize,
    /// Always null: the bridge has no default task deadline.
    pub default_deadline_at: Option<String>,
    /// Always null: the bridge injects no consumption budget.
    pub consumption_budget: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthCapabilities {
    pub persistent_state: bool,
    pub cross_instance_dedupe: bool,
    pub restart_recovery: bool,
    pub wait_cancel_keeps_job: bool,
    pub optional_markdown_result: bool,
    pub process_logs_exposed: bool,
    pub continuable_sessions: bool,
    pub finish_receipt_only: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthResponse {
    pub instance_id: String,
    pub bridge_version: String,
    pub contract_version: u32,
    pub adapters: Vec<AdapterHealth>,
    pub workers: Vec<AdapterHealth>,
    pub limits: HealthLimits,
    pub capabilities: HealthCapabilities,
}

#[derive(Clone)]
pub struct BridgeServer {
    registry: Arc<Registry>,
}

impl BridgeServer {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self { registry }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    fn health(&self) -> HealthResponse {
        let config = &self.registry.config;
        let adapters = LEGACY_WORKER_IDS
            .into_iter()
            .map(|id| AdapterHealth::describe(id, config.adapter(id).as_deref()))
            .collect();
        let workers = config
            .adapters
            .iter()
            .map(|(id, adapter)| AdapterHealth::describe(id, Some(adapter.as_ref())))
            .collect();
        HealthResponse {
            instance_id: config.instance_id.clone(),
            bridge_version: config.bridge_version.to_string(),
            contract_version: CONTRACT_VERSION,
            adapters,
            workers,
            limits: HealthLimits {
                max_active_jobs: config.max_active_jobs,
                max_retained_jobs: config.max_retained_jobs,
                max_final_bytes: config.max_final_bytes,
                max_protocol_bytes: config.max_protocol_bytes,
                default_deadline_at: None,
                consumption_budget: None,
            },
            capabilities: HealthCapabilities {
                persistent_state: false,
                cross_instance_dedupe: false,
                restart_recovery: false,
                wait_cancel_keeps_job: true,
                optional_markdown_result: true,
                process_logs_exposed: false,
                continuable_sessions: true,
                finish_receipt_only: true,
            },
        }
    }

    fn launch(
        &self,
        outcome: Result<SubmitOutcome, BridgeError>,
    ) -> Result<CallToolResult, McpError> {
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => return domain_error(error),
        };
        let job = outcome.job;
        let response = SubmitResponse {
            job_id: job.id.clone(),
            instance_id: job.instance_id.clone(),
            status: outcome.status.to_string(),
            accepted: true,
            reused: outcome.reused,
            turn: outcome.turn,
            continuable: job.continuable,
        };
        if !outcome.reused {
            let config = &self.registry.config;
            let adapter = config
                .adapter(&job.task.adapter)
                .ok_or_else(|| McpError::internal_error("accepted adapter disappeared", None))?;
            tokio::spawn(supervisor::run(
                self.registry.clone(),
                job,
                adapter,
                config.redactor.clone(),
            ));
        }
        structured(&response)
    }

    fn submit(&self, arguments: &Value) -> Result<CallToolResult, McpError> {
        let request: SubmitRequest = decode(arguments)?;
        let continuable = request.continuable;
        self.launch(self.registry.submit_mode(request.into(), continuable))
    }

    fn continue_job(&self, arguments: &Value) -> Result<CallToolResult, McpError> {
        let request: ContinueRequest = decode(arguments)?;
        self.launch(self.registry.continue_job(ContinueInput {
            job_id: request.job_id,
            request_id: request.request_id,
            prompt: request.prompt,
            task_file: request.task_file,
            deadline_at: request.deadline_at,
            deadline_ms: request.deadline_ms,
        }))
    }

    async fn finish(&self, arguments: &Value) -> Result<CallToolResult, McpError> {
        let request: FinishRequest = decode(arguments)?;
        match self.registry.finish(&request.job_id).await {
            Ok(mut result) => {
                if request.receipt_only {
                    result.worker_final_output = None;
                }
                structured(&result)
            }
            Err(error) => domain_error(error),
        }
    }

    async fn wait(&self, arguments: &Value) -> Result<CallToolResult, McpError> {
        let request: WaitRequest = decode(arguments)?;
        match self.registry.wait(&request.job_id, request.wait_ms).await {
            Ok(WaitOutcome::Pending {
                status,
                elapsed_ms,
                activity,
                turn,
            }) => structured(&WaitResponse {
                state: "pending".to_string(),
                job_id: request.job_id,
                status: Some(status.to_string()),
                elapsed_ms: Some(elapsed_ms),
                job_elapsed_ms: activity.job_elapsed_ms,
                last_activity_age_ms: activity.last_activity_age_ms,
                protocol_events_seen: activity.protocol_events_seen,
                steps_completed: activity.steps_completed,
                result: None,
                turn,
                turn_result: None,
            }),
            Ok(WaitOutcome::Turn {
                needs_input,
                snapshot,
            }) => {
                let state = if needs_input {
                    "needs_input"
                } else {
                    "turn_ready"
                };
                structured(&WaitResponse {
                    state: state.to_owned(),
                    job_id: request.job_id,
                    status: Some(state.to_owned()),
                    elapsed_ms: None,
                    job_elapsed_ms: None,
                    last_activity_age_ms: None,
                    protocol_events_seen: None,
                    steps_completed: None,
                    result: None,
                    turn: Some(snapshot.turn),
                    turn_result: Some(snapshot),
                })
            }
            Ok(WaitOutcome::Final(result)) => structured(&WaitResponse {
                state: "final".to_string(),
                job_id: result.job_id.clone(),
                status: Some(result.status.as_str().to_string()),
                elapsed_ms: None,
                job_elapsed_ms: None,
                last_activity_age_ms: None,
                protocol_events_seen: None,
                steps_completed: None,
                result: Some(result),
                turn: None,
                turn_result: None,
            }),
            Err(error) => domain_error(error),
        }
    }

    async fn cancel(&self, arguments: &Value) -> Result<CallToolResult, McpError> {
        let request: CancelRequest = decode(arguments)?;
        match self.registry.cancel(&request.job_id).await {
            Ok(result) => structured(&CancelResponse {
                job_id: request.job_id,
                cancelled: result.status == crate::jobs::TerminalStatus::Cancelled,
                result,
            }),
            Err(error) => domain_error(error),
        }
    }
}

impl ServerHandler for BridgeServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "harness-bridge",
                self.registry.config.bridge_version,
            ))
            .with_instructions(
                "Worker bridge for single-turn results and explicit multi-turn jobs. \
                 Call harness_wait for the current result. Use harness_continue to send another turn \
                 or harness_finish to close a ready job. Ending a wait does not cancel the job.",
            )
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
    }

    fn supported_protocol_versions(&self) -> std::borrow::Cow<'static, [ProtocolVersion]> {
        std::borrow::Cow::Owned(vec![
            ProtocolVersion::V_2025_06_18,
            ProtocolVersion::V_2025_11_25,
        ])
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<ListToolsResult, McpError>> + Send {
        std::future::ready(Ok(ListToolsResult {
            tools: vec![
                tool::<HealthRequest, HealthResponse>(
                    "harness_health",
                    "Return this instance_id, configured adapter versions, declared capabilities and limits. Read-only: no credential probe and no worker spawn.",
                    read_only(),
                ),
                tool::<SubmitRequest, SubmitResponse>(
                    "harness_submit",
                    "Accept a frozen task for a configured worker. Set continuable to suspend after a successful turn and keep the native session private.",
                    mutating(),
                ),
                tool::<WaitRequest, WaitResponse>(
                    "harness_wait",
                    "Wait for a suspended turn or terminal result. Omit wait_ms when the host permits a long call; otherwise use a long window below the host RPC timeout. On pending, wait on the same job_id; do not resubmit. Ending this call does not stop the worker.",
                    read_only(),
                ),
                tool::<ContinueRequest, SubmitResponse>(
                    "harness_continue",
                    "Accept one explicit follow-up for a suspended job. Replay the same request_id and input to recover its receipt.",
                    mutating_idempotent(),
                ),
                tool::<FinishRequest, FinalResult>(
                    "harness_finish",
                    "Close a ready job and return its terminal result. If you already read the answer, set receipt_only=true to receive the same settlement facts without the answer.",
                    mutating_idempotent(),
                ),
                tool::<CancelRequest, CancelResponse>(
                    "harness_cancel",
                    "Explicitly cancel a job and return its terminal result plus process cleanup evidence. Repeated calls are idempotent.",
                    mutating_idempotent(),
                ),
            ],
            next_cursor: None,
            ..Default::default()
        }))
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl std::future::Future<Output = Result<CallToolResponse, McpError>> + Send {
        let name = request.name.into_owned();
        let arguments = request
            .arguments
            .map(Value::Object)
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        let server = self.clone();
        Box::pin(async move {
            let result = match name.as_str() {
                "harness_health" => {
                    let _: HealthRequest = decode(&arguments)?;
                    structured(&server.health())
                }
                "harness_submit" => server.submit(&arguments),
                "harness_continue" => server.continue_job(&arguments),
                "harness_finish" => server.finish(&arguments).await,
                "harness_wait" => server.wait(&arguments).await,
                "harness_cancel" => server.cancel(&arguments).await,
                other => Err(McpError::invalid_params(
                    format!("unknown tool: {other}"),
                    None,
                )),
            };
            result.map(CallToolResponse::from)
        })
    }
}

fn tool<I, R>(name: &'static str, description: &'static str, annotations: ToolAnnotations) -> Tool
where
    I: JsonSchema + 'static,
    R: JsonSchema + 'static,
{
    Tool::new(name, description, Arc::new(JsonObject::new()))
        .with_input_schema::<I>()
        .with_output_schema::<R>()
        .with_annotations(annotations)
}

fn read_only() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(true)
        .destructive(false)
        .idempotent(true)
        .open_world(false)
}

fn mutating() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .idempotent(false)
        .open_world(true)
}

fn mutating_idempotent() -> ToolAnnotations {
    ToolAnnotations::new()
        .read_only(false)
        .destructive(true)
        .idempotent(true)
        .open_world(false)
}

fn decode<T: serde::de::DeserializeOwned>(arguments: &Value) -> Result<T, McpError> {
    serde_json::from_value(arguments.clone()).map_err(|error| {
        McpError::invalid_params(format!("invalid request arguments: {error}"), None)
    })
}

fn structured<T: Serialize>(value: &T) -> Result<CallToolResult, McpError> {
    let json = serde_json::to_value(value)
        .map_err(|error| McpError::internal_error(format!("serialize result: {error}"), None))?;
    Ok(CallToolResult::structured(json))
}

fn domain_error(error: BridgeError) -> Result<CallToolResult, McpError> {
    let payload = serde_json::to_value(&error).unwrap_or(Value::Null);
    let mut result = CallToolResult::structured_error(payload.clone());
    result.content = vec![
        ContentBlock::text(error.to_string()),
        ContentBlock::text(payload.to_string()),
    ];
    Ok(result)
}
