//! Host-only proposal and review calls for the bound project.

use rmcp::ErrorData as McpError;
use rmcp::model::CallToolResult;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use xuanling_memory::assist_case::{CaseTaxonomy, ENTITY_TAG_PREFIX, valid_case_id};
use xuanling_memory::proposal::{
    CandidateCreateRequest, CandidateGetRequest, CandidateReplaceRequest, MemoryPayload,
    ProposalView, RecordGetRequest,
};
use xuanling_memory::{MemoryKind, MemoryStore, ToolError, ToolErrorCode};

use super::{AssistServer, Binding, GetInput, domain_failure, result, valid_id, valid_phrase};

pub(super) const PROPOSE: &str = "memory_assist_propose";
const ASSIST_TAG: &str = "xl:assist:v1";

#[derive(Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ProposalOperation {
    DecisionCreate,
    DecisionReplace,
    ObservationCreate,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ProposeInput {
    operation: ProposalOperation,
    proposal_id: String,
    idempotency_key: String,
    topic: Option<String>,
    value: Option<String>,
    user_quote: Option<String>,
    target_record_id: Option<String>,
    target_revision: Option<u64>,
    observation: Option<Observation>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Observation {
    symptom: String,
    #[serde(default)]
    conditions: Vec<String>,
    checks: Vec<String>,
    evidence_note: String,
    source: Option<GetInput>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct ProposalDiff {
    pub(super) proposal: ProposalView,
    before: Option<String>,
    after: String,
    evidence_kind: &'static str,
    source_status: &'static str,
}

struct Prepared {
    payload: MemoryPayload,
    before: Option<String>,
    after: String,
    source_status: &'static str,
}

impl AssistServer {
    pub(super) async fn propose(
        &self,
        binding: &std::sync::Arc<Binding>,
        req: ProposeInput,
    ) -> Result<CallToolResult, McpError> {
        if !valid_id(&req.proposal_id) || !valid_id(&req.idempotency_key) {
            return domain_failure(invalid("invalid proposal identity"));
        }
        let store = match open_control_store(binding).await {
            Ok(store) => store,
            Err(error) => return domain_failure(error),
        };
        let scope = binding.project_scope();
        let proposer_id = binding.actor_id.clone().expect("control has a bound actor");
        let target = match (&req.target_record_id, req.target_revision) {
            (Some(record_id), Some(revision)) if valid_id(record_id) && revision > 0 => {
                Some((record_id.clone(), revision))
            }
            (None, None) => None,
            _ => return domain_failure(invalid("specify both target identity and revision")),
        };
        let prepared = match prepare(&store, binding, &req, target.as_ref()).await {
            Ok(prepared) => prepared,
            Err(error) => return domain_failure(error),
        };
        if !self.binding_still_current(binding).await {
            return super::failure(
                ToolErrorCode::OutsideCapability,
                "outside the current memory assist binding",
            );
        }
        let proposal = if let Some((target_record_id, target_revision)) = target {
            store
                .candidate_replace(&CandidateReplaceRequest {
                    proposal_id: req.proposal_id,
                    idempotency_key: req.idempotency_key,
                    namespace: binding.namespace.clone(),
                    scope,
                    proposer_id,
                    target_record_id,
                    target_revision,
                    payload: prepared.payload,
                })
                .await
        } else {
            store
                .candidate_create(&CandidateCreateRequest {
                    proposal_id: req.proposal_id,
                    idempotency_key: req.idempotency_key,
                    namespace: binding.namespace.clone(),
                    scope,
                    proposer_id,
                    payload: prepared.payload,
                })
                .await
        };
        match proposal {
            Ok(proposal) => result(ProposalDiff {
                proposal,
                before: prepared.before,
                after: prepared.after,
                evidence_kind: match req.operation {
                    ProposalOperation::ObservationCreate => "current_entity_observation",
                    _ => "user_decision",
                },
                source_status: prepared.source_status,
            }),
            Err(error) => domain_failure(error),
        }
    }
}

#[allow(clippy::result_large_err)]
async fn open_control_store(binding: &Binding) -> Result<MemoryStore, ToolError> {
    let snapshot = xuanling_memory::store::AssistReadSnapshot::open(&binding.database).await?;
    drop(snapshot);
    MemoryStore::open(&binding.database, 150).await
}

#[allow(clippy::result_large_err)]
async fn prepare(
    store: &MemoryStore,
    binding: &Binding,
    req: &ProposeInput,
    target: Option<&(String, u64)>,
) -> Result<Prepared, ToolError> {
    match req.operation {
        ProposalOperation::ObservationCreate => {
            let observation = req
                .observation
                .as_ref()
                .ok_or_else(|| invalid("observation is required"))?;
            if req.topic.is_some()
                || req.value.is_some()
                || req.user_quote.is_some()
                || target.is_some()
            {
                return Err(invalid("observations create independent cases"));
            }
            prepare_observation(store, binding, observation).await
        }
        operation => {
            if req.observation.is_some()
                || matches!(operation, ProposalOperation::DecisionReplace) != target.is_some()
            {
                return Err(invalid("decision operation must match its target"));
            }
            let topic = req
                .topic
                .as_deref()
                .filter(|s| valid_case_id(s))
                .ok_or_else(|| invalid("valid decision topic required"))?;
            let value = req
                .value
                .as_deref()
                .filter(|v| valid_phrase(v))
                .ok_or_else(|| invalid("decision value required"))?;
            let quote = req
                .user_quote
                .as_deref()
                .filter(|v| valid_note(v))
                .ok_or_else(|| invalid("explicit user evidence required"))?;
            let topic_tag = format!("xl:decision:{topic}");
            let mut kind = MemoryKind::Fact;
            let mut before = None;
            if let Some((id, revision)) = target {
                let scope = binding.project_scope();
                let target_request = RecordGetRequest {
                    namespace: binding.namespace.clone(),
                    scope: scope.clone(),
                    record_id: id.clone(),
                    revision: Some(*revision),
                };
                let old = store.record_get(&target_request).await?;
                if !matches!(old.kind, MemoryKind::Fact | MemoryKind::Preference)
                    || old
                        .tags
                        .iter()
                        .any(|tag| tag.starts_with("xl:decision:") && tag != &topic_tag)
                {
                    return Err(invalid("target is not a decision on this topic"));
                }
                let current = store
                    .record_get(&RecordGetRequest {
                        revision: None,
                        ..target_request
                    })
                    .await?;
                if current.status != xuanling_memory::RecordStatus::Active
                    || current.revision != *revision
                {
                    let replay = store
                        .candidate_get(&CandidateGetRequest {
                            namespace: binding.namespace.clone(),
                            scope,
                            proposal_id: req.proposal_id.clone(),
                        })
                        .await;
                    if !replay.is_ok_and(|p| {
                        p.target_record_id.as_ref() == Some(id)
                            && p.target_revision == Some(*revision)
                    }) {
                        return Err(ToolError::new(
                            ToolErrorCode::Conflict,
                            "memory.assist.propose",
                            "target revision changed",
                        ));
                    }
                }
                kind = old.kind;
                before = Some(bounded_preview(
                    decision_tags(&old.tags).map_or(old.content.as_str(), |(_, value)| value),
                ));
            }
            Ok(Prepared {
                payload: payload(
                    kind,
                    topic.to_owned(),
                    format!("{topic}: {value}\nUser evidence: {quote}"),
                    vec![ASSIST_TAG.into(), topic_tag, format!("xl:value:{value}")],
                ),
                before,
                after: value.to_owned(),
                source_status: "user_attested",
            })
        }
    }
}

#[allow(clippy::result_large_err)]
async fn prepare_observation(
    store: &MemoryStore,
    binding: &Binding,
    observation: &Observation,
) -> Result<Prepared, ToolError> {
    let taxonomy: CaseTaxonomy = binding
        .taxonomy
        .as_ref()
        .ok_or_else(|| invalid("host case taxonomy required"))
        .and_then(|taxonomy| {
            serde_json::from_value(taxonomy.clone())
                .map_err(|_| invalid("invalid host case taxonomy"))
        })?;
    if !taxonomy.is_valid()
        || !taxonomy
            .symptoms
            .iter()
            .any(|entry| entry.id == observation.symptom)
        || observation.checks.is_empty()
        || !valid_note(&observation.evidence_note)
        || !registered_terms(&observation.conditions, &taxonomy.conditions)
        || !registered_terms(&observation.checks, &taxonomy.checks)
    {
        return Err(invalid(
            "registered clues and an observed check are required",
        ));
    }
    let mut tags = vec![
        ASSIST_TAG.into(),
        format!("{ENTITY_TAG_PREFIX}{}", taxonomy.current_entity),
        format!("xl:symptom:{}", observation.symptom),
    ];
    tags.extend(
        observation
            .conditions
            .iter()
            .map(|value| format!("xl:condition:{value}")),
    );
    tags.extend(
        observation
            .checks
            .iter()
            .map(|value| format!("xl:check:{value}")),
    );
    tags.sort_unstable();
    tags.dedup();
    let mut content = format!(
        "{}: {}\n{}",
        taxonomy.current_entity, observation.symptom, observation.evidence_note
    );
    let source_status = if let Some(source) = &observation.source {
        if !binding.permits_read(&source.scope)
            || !valid_id(&source.record_id)
            || source.revision == 0
        {
            return Err(ToolError::new(
                ToolErrorCode::OutsideCapability,
                "memory.assist.propose",
                "source outside the bound read scopes",
            ));
        }
        store
            .record_get(&RecordGetRequest {
                namespace: binding.namespace.clone(),
                scope: source.scope.clone(),
                record_id: source.record_id.clone(),
                revision: Some(source.revision),
            })
            .await?;
        content.push_str(&format!(
            "\nAnalogy source: {}",
            serde_json::json!({
                "scope":source.scope,"record_id":source.record_id,"revision":source.revision
            })
        ));
        "source_record"
    } else {
        "current_entity_only"
    };
    Ok(Prepared {
        payload: payload(
            MemoryKind::Solution,
            format!("{} {}", taxonomy.current_entity, observation.symptom),
            content,
            tags,
        ),
        before: None,
        after: observation.evidence_note.clone(),
        source_status,
    })
}

fn registered_terms(values: &[String], registry: &[xuanling_memory::assist_case::Term]) -> bool {
    values.len() <= 8
        && values
            .iter()
            .all(|value| registry.iter().any(|entry| &entry.id == value))
}

fn payload(kind: MemoryKind, title: String, content: String, tags: Vec<String>) -> MemoryPayload {
    MemoryPayload {
        kind,
        title: Some(title),
        content,
        tags,
        summary: None,
        applicability: Default::default(),
        pinned: false,
    }
}

fn valid_note(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512 && !value.chars().any(char::is_control)
}

fn bounded_preview(value: &str) -> String {
    const PREVIEW_LIMIT: usize = 512;
    if value.len() <= PREVIEW_LIMIT {
        return value.to_owned();
    }
    let cut = value.floor_char_boundary(PREVIEW_LIMIT);
    format!("{}…", &value[..cut])
}

fn invalid(message: &str) -> ToolError {
    ToolError::new(
        ToolErrorCode::InvalidInput,
        "memory.assist.propose",
        message,
    )
}

pub(super) fn decision_tags(tags: &[String]) -> Option<(&str, &str)> {
    let mut topics = tags
        .iter()
        .filter_map(|tag| tag.strip_prefix("xl:decision:"));
    let mut values = tags.iter().filter_map(|tag| tag.strip_prefix("xl:value:"));
    let (topic, value) = (topics.next()?, values.next()?);
    if topics.next().is_some()
        || values.next().is_some()
        || !valid_case_id(topic)
        || !valid_phrase(value)
    {
        return None;
    }
    Some((topic, value))
}

pub(super) const REVIEW: &str = "memory_assist_review";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewInput {
    proposal_id: String,
    expected_proposal_revision: u64,
    idempotency_key: String,
    decision: xuanling_memory::ReviewDecision,
}

impl AssistServer {
    pub(super) async fn review(
        &self,
        binding: &std::sync::Arc<Binding>,
        req: ReviewInput,
    ) -> Result<CallToolResult, McpError> {
        if !valid_id(&req.proposal_id)
            || !valid_id(&req.idempotency_key)
            || req.expected_proposal_revision != 1
        {
            return domain_failure(invalid(
                "review requires the pending proposal revision and identities",
            ));
        }
        let store = match open_control_store(binding).await {
            Ok(store) => store,
            Err(error) => return domain_failure(error),
        };
        let scope = binding.project_scope();
        let candidate = match store
            .candidate_get(&CandidateGetRequest {
                namespace: binding.namespace.clone(),
                scope: scope.clone(),
                proposal_id: req.proposal_id.clone(),
            })
            .await
        {
            Ok(proposal) => proposal,
            Err(error) => return domain_failure(error),
        };
        if !candidate
            .payload
            .as_ref()
            .is_some_and(|payload| payload.tags.iter().any(|tag| tag == ASSIST_TAG))
        {
            return super::failure(
                ToolErrorCode::OutsideCapability,
                "proposal outside the current memory assist binding",
            );
        }
        if !self.binding_still_current(binding).await {
            return super::failure(
                ToolErrorCode::OutsideCapability,
                "outside the current memory assist binding",
            );
        }
        let reviewer_id = binding.actor_id.clone().expect("control has a bound actor");
        let review_request = xuanling_memory::ReviewRequest {
            namespace: binding.namespace.clone(),
            scope,
            reviewer_id: reviewer_id.clone(),
            proposal_id: req.proposal_id,
            expected_proposal_revision: req.expected_proposal_revision,
            idempotency_key: req.idempotency_key,
            decision: req.decision,
            comment: None,
        };
        match store.review(&review_request).await {
            Ok(terminal)
                if terminal.review.as_ref().is_some_and(|review| {
                    review.decision == req.decision
                        && review.reviewer_id == reviewer_id
                        && review.expected_proposal_revision == req.expected_proposal_revision
                }) =>
            {
                result(terminal)
            }
            Ok(_) => super::failure(
                ToolErrorCode::Conflict,
                "review retry differs from the settled decision",
            ),
            Err(error) => domain_failure(error),
        }
    }
}
