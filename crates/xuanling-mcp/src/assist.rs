//! Host-bound stdio endpoint with its own tool catalog and dispatch.

use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, ListToolsResult,
    MetaObject, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use xuanling_memory::{ToolError, ToolErrorCode};
use xuanling_memory::{scope::MemoryScope, store::AssistReadSnapshot};

use crate::XuanlingServer;

#[path = "assist_control.rs"]
mod control;

const MAX_CONFIG_BYTES: u64 = 128 * 1024;
const MAX_SCOPES: usize = 32;
const MAX_OPAQUE_ID_BYTES: usize = 128;
const CALL_BUDGET: std::time::Duration = std::time::Duration::from_millis(750);
const SEARCH: &str = "memory_assist_search";
const GET: &str = "memory_assist_get";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Agent,
    Control,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    version: u32,
    mode: Mode,
    pub(crate) namespace: String,
    project_id: String,
    database: PathBuf,
    generation: u64,
    #[serde(default)]
    pub(crate) read_scopes: Vec<MemoryScope>,
    pub(crate) hardware: Option<Value>,
    actor_id: Option<String>,
}

impl Binding {
    fn same_endpoint(&self, other: &Self) -> bool {
        self.version == other.version
            && self.mode == other.mode
            && self.namespace == other.namespace
            && self.project_id == other.project_id
            && self.database == other.database
    }

    pub(crate) fn project_scope(&self) -> MemoryScope {
        MemoryScope::Project {
            project_id: self.project_id.clone(),
        }
    }

    fn permits_read(&self, scope: &MemoryScope) -> bool {
        *scope == self.project_scope() || self.read_scopes.contains(scope)
    }

    fn validate(&self) -> bool {
        self.version == 1
            && self.generation > 0
            && self.database.is_absolute()
            && valid_id(&self.namespace)
            && valid_id(&self.project_id)
            && self.read_scopes.len() <= MAX_SCOPES
            && self.read_scopes.iter().all(|scope| match scope {
                MemoryScope::Global => false,
                MemoryScope::Project { project_id } => valid_id(project_id),
                MemoryScope::Workspace {
                    project_id,
                    workspace_id,
                } => valid_id(project_id) && valid_id(workspace_id),
            })
            && match self.mode {
                Mode::Agent => self.actor_id.is_none(),
                Mode::Control => self.actor_id.as_deref().is_some_and(valid_id),
            }
    }
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty()
        && value.len() <= MAX_OPAQUE_ID_BYTES
        && !value.chars().any(char::is_control)
}

async fn read_binding(path: PathBuf) -> Option<Binding> {
    tokio::task::spawn_blocking(move || {
        let file = File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return None;
        }
        let binding: Binding = serde_json::from_slice(&bytes).ok()?;
        binding.validate().then_some(binding)
    })
    .await
    .ok()?
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchMode {
    #[default]
    Explicit,
    Automatic,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchInput {
    pub(crate) symptom: String,
    #[serde(default)]
    pub(crate) conditions: Vec<String>,
    #[serde(default)]
    pub(crate) mode: SearchMode,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    scope: MemoryScope,
    record_id: String,
    revision: u64,
}

#[derive(Serialize, JsonSchema)]
struct SearchOutput {
    items: Vec<Value>,
}

#[derive(Serialize, JsonSchema)]
struct GetOutput {
    item: Option<Value>,
}

/// An explicitly enabled MCP endpoint using credentials supplied by the host.
#[derive(Clone)]
pub struct AssistServer {
    path: Arc<Path>,
    binding: Arc<Mutex<Arc<Binding>>>,
}

impl AssistServer {
    /// Load the initial binding without opening the database.
    pub async fn from_config(path: PathBuf) -> anyhow::Result<Self> {
        anyhow::ensure!(path.is_absolute(), "assist config path must be absolute");
        let binding = read_binding(path.clone())
            .await
            .ok_or_else(|| anyhow::anyhow!("invalid or unavailable memory assist config"))?;
        Ok(Self {
            path: Arc::from(path),
            binding: Arc::new(Mutex::new(Arc::new(binding))),
        })
    }

    async fn current_binding(&self) -> Option<Arc<Binding>> {
        let mut accepted = self.binding.lock().await;
        let next = read_binding(self.path.to_path_buf()).await?;
        if !accepted.same_endpoint(&next) || next.generation < accepted.generation {
            return None;
        }
        if next.generation == accepted.generation {
            return (**accepted == next).then(|| accepted.clone());
        }
        *accepted = Arc::new(next);
        Some(accepted.clone())
    }

    async fn binding_still_current(&self, binding: &Arc<Binding>) -> bool {
        self.current_binding()
            .await
            .is_some_and(|current| Arc::ptr_eq(&current, binding))
    }

    /// Use one filter for discovery and for the actual call boundary.
    fn catalog(mode: Mode) -> Vec<Tool> {
        match mode {
            Mode::Agent => vec![
                read_tool::<SearchInput, SearchOutput>(
                    SEARCH,
                    "Find approved hardware observations within the host's exact read grants.",
                ),
                read_tool::<GetInput, GetOutput>(
                    GET,
                    "Read an exact version reference within the host's read grants.",
                ),
            ],
            Mode::Control => vec![
                Tool::new(
                    control::PROPOSE,
                    "Create a pending proposal and return its approval diff.",
                    Arc::new(Map::new()),
                )
                .with_input_schema::<control::ProposeInput>()
                .with_output_schema::<control::ProposalDiff>()
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(false)
                        .idempotent(true)
                        .open_world(false),
                ),
                Tool::new(
                    control::REVIEW,
                    "Settle one explicitly authorized proposal at the shown revision.",
                    Arc::new(Map::new()),
                )
                .with_input_schema::<control::ReviewInput>()
                .with_output_schema::<xuanling_memory::ProposalView>()
                .with_annotations(
                    ToolAnnotations::new()
                        .read_only(false)
                        .destructive(true)
                        .idempotent(true)
                        .open_world(false),
                ),
            ],
        }
    }

    async fn dispatch(&self, request: CallToolRequestParams) -> Result<CallToolResult, McpError> {
        let name = request.name.as_ref();
        let Some(binding) = self.current_binding().await else {
            return if name == SEARCH {
                result(SearchOutput { items: Vec::new() })
            } else {
                failure(
                    ToolErrorCode::OutsideCapability,
                    "outside the current memory assist binding",
                )
            };
        };
        if !Self::catalog(binding.mode)
            .iter()
            .any(|tool| tool.name == name)
        {
            return Err(McpError::invalid_params("unknown memory assist tool", None));
        }
        let arguments = request.arguments.unwrap_or_default();
        let response = match name {
            control::PROPOSE => self.propose(&binding, parse(arguments)?).await?,
            control::REVIEW => self.review(&binding, parse(arguments)?).await?,
            SEARCH => {
                let input: SearchInput = parse(arguments)?;
                if !valid_phrase(&input.symptom)
                    || input.conditions.len() > 8
                    || !input
                        .conditions
                        .iter()
                        .all(|condition| valid_phrase(condition))
                {
                    return Err(McpError::invalid_params(
                        "invalid memory assist clues",
                        None,
                    ));
                }
                let mut snapshot = match AssistReadSnapshot::open(&binding.database).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => return domain_failure(error),
                };
                crate::handlers::assist_search(&mut snapshot, &binding, input).await?
            }
            GET => {
                let input: GetInput = parse(arguments)?;
                if !valid_id(&input.record_id) || input.revision == 0 {
                    return Err(McpError::invalid_params("invalid revision reference", None));
                }
                if !binding.permits_read(&input.scope) {
                    return failure(
                        ToolErrorCode::OutsideCapability,
                        "outside the current memory assist binding",
                    );
                }
                let mut snapshot = match AssistReadSnapshot::open(&binding.database).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => return domain_failure(error),
                };
                let hash = match snapshot
                    .version_hash(
                        &binding.namespace,
                        &input.scope,
                        &input.record_id,
                        input.revision,
                    )
                    .await
                {
                    Ok(hash) => hash,
                    Err(error) => return domain_failure(error),
                };
                let item = if let Some(hash) = hash {
                    let tags = match snapshot
                        .version_tags(
                            &binding.namespace,
                            &input.scope,
                            &input.record_id,
                            input.revision,
                        )
                        .await
                    {
                        Ok(tags) => tags,
                        Err(error) => return domain_failure(error),
                    };
                    let mut item = json!({"scope":input.scope,"record_id":input.record_id,"revision":input.revision,"content_sha256":hash});
                    if let Some((topic, value)) = control::decision_tags(&tags) {
                        item["decision"] = json!({"topic":topic,"value":value});
                    }
                    Some(item)
                } else {
                    None
                };
                result(GetOutput { item })?
            }
            _ => unreachable!("catalog and dispatch agree"),
        };
        if !self.binding_still_current(&binding).await {
            return if name == SEARCH {
                result(SearchOutput { items: Vec::new() })
            } else {
                failure(
                    ToolErrorCode::OutsideCapability,
                    "outside the current memory assist binding",
                )
            };
        }
        Ok(response)
    }
}

impl ServerHandler for AssistServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "xuanling-mcp",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_protocol_version(ProtocolVersion::V_2025_11_25);
        info.meta = Some(MetaObject(Map::from_iter([(
            "xuanling.memory_assist_version".into(),
            json!("1"),
        )])));
        info
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        XuanlingServer::new().supported_protocol_versions()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        if request.is_some_and(|params| params.cursor.is_some()) {
            return Err(McpError::invalid_params(
                "memory assist has no following page",
                None,
            ));
        }
        let tools = self
            .current_binding()
            .await
            .map_or_else(Vec::new, |binding| Self::catalog(binding.mode));
        Ok(ListToolsResult {
            tools,
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        within_call_budget(&context.ct, self.dispatch(request))
            .await
            .map(CallToolResponse::from)
    }
}

fn read_tool<I: JsonSchema + 'static, O: JsonSchema + 'static>(
    name: &'static str,
    description: &'static str,
) -> Tool {
    Tool::new(name, description, Arc::new(Map::new()))
        .with_input_schema::<I>()
        .with_output_schema::<O>()
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        )
}

fn parse<T: serde::de::DeserializeOwned>(args: Map<String, Value>) -> Result<T, McpError> {
    serde_json::from_value(Value::Object(args))
        .map_err(|_| McpError::invalid_params("invalid memory assist arguments", None))
}

pub(crate) fn result(value: impl Serialize) -> Result<CallToolResult, McpError> {
    let value = serde_json::to_value(value)
        .map_err(|_| McpError::internal_error("could not encode memory assist result", None))?;
    Ok(CallToolResult::structured(value))
}

fn failure(code: ToolErrorCode, message: &str) -> Result<CallToolResult, McpError> {
    let error = ToolError::new(code, "memory.assist", message);
    Ok(CallToolResult::structured_error(
        serde_json::to_value(error).expect("error serializes"),
    ))
}

fn valid_phrase(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 160 && !value.chars().any(char::is_control)
}

pub(crate) fn domain_failure(error: ToolError) -> Result<CallToolResult, McpError> {
    // Store operations may include diagnostic details. The assist boundary
    // exposes only the code for the configured, host-private resource.
    failure(error.code, "memory assist operation failed")
}

fn outcome_error(code: &str, message: &str) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::structured_error(json!({
        "code":code, "message":message, "operation":"memory.assist"
    })))
}

async fn within_call_budget(
    cancellation: &tokio_util::sync::CancellationToken,
    call: impl Future<Output = Result<CallToolResult, McpError>>,
) -> Result<CallToolResult, McpError> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => failure(ToolErrorCode::Cancelled, "memory assist cancelled"),
        outcome = tokio::time::timeout(CALL_BUDGET, call) => match outcome {
            Ok(response) => response,
            Err(_) => outcome_error("timeout", "memory assist deadline expired"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn assist_cancellation_wins_before_a_ready_response() {
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let outcome = within_call_budget(&token, async { panic!("cancelled call polled") })
            .await
            .unwrap();
        assert_eq!(outcome.structured_content.unwrap()["code"], "cancelled");
    }
}
