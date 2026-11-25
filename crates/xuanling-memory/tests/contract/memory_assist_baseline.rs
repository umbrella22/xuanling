//! Legacy differential oracles for a frozen, entirely synthetic recall corpus.

use serde::Deserialize;
use xuanling_memory::{
    MemoryKind, MemoryStore,
    proposal::{
        CandidateCreateRequest, MemoryPayload, ReviewDecision, ReviewRequest, ScopeMode,
        SearchRequestV2,
    },
    scope::MemoryScope,
};

#[derive(Deserialize)]
struct Corpus {
    namespace: String,
    current_project: String,
    read_project: String,
    symptom: String,
    expected_order: Vec<String>,
    records: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    namespace: Option<String>,
    project: String,
    workspace: Option<String>,
    title: String,
    body: String,
    tags: Vec<String>,
    #[serde(default)]
    pending: bool,
}

fn project(id: &str) -> MemoryScope {
    MemoryScope::Project {
        project_id: id.into(),
    }
}

#[tokio::test]
async fn assist_baseline_scope_and_case_relevance_differential() {
    let fixture: Corpus =
        serde_json::from_str(include_str!("../fixtures/authorized-recall-v1.json")).unwrap();
    let store = MemoryStore::open_in_memory().await.unwrap();
    for case in fixture.records {
        let scope = case.workspace.map_or_else(
            || project(&case.project),
            |workspace_id| MemoryScope::Workspace {
                project_id: case.project.clone(),
                workspace_id,
            },
        );
        let namespace = case.namespace.unwrap_or_else(|| fixture.namespace.clone());
        store
            .candidate_create(&CandidateCreateRequest {
                proposal_id: case.id.clone(),
                idempotency_key: format!("create-{}", case.id),
                proposer_id: "synthetic-operator".into(),
                namespace: namespace.clone(),
                scope: scope.clone(),
                payload: MemoryPayload {
                    kind: MemoryKind::Solution,
                    title: Some(case.title),
                    content: case.body,
                    tags: case.tags,
                    summary: None,
                    applicability: Default::default(),
                    pinned: false,
                },
            })
            .await
            .unwrap();
        if !case.pending {
            store
                .review(&ReviewRequest {
                    idempotency_key: format!("review-{}", case.id),
                    reviewer_id: "synthetic-operator".into(),
                    namespace,
                    scope,
                    proposal_id: case.id,
                    expected_proposal_revision: 1,
                    decision: ReviewDecision::Approve,
                    comment: None,
                })
                .await
                .unwrap();
        }
    }
    let req = SearchRequestV2 {
        namespace: fixture.namespace,
        scope: project(&fixture.current_project),
        scope_mode: ScopeMode::Exact,
        query: fixture.symptom,
        applicability: None,
        candidate_limit: 30,
        limit: 10,
    };
    for scope_mode in [ScopeMode::Exact, ScopeMode::Ancestors] {
        let result = store
            .search_v2(&SearchRequestV2 {
                scope_mode,
                ..req.clone()
            })
            .await
            .unwrap();
        let ids: Vec<_> = result
            .items
            .iter()
            .map(|item| item.record.id.as_str())
            .collect();
        assert!(ids.is_empty(), "legacy must not see sibling cases: {ids:?}");
        assert_ne!(ids, fixture.expected_order);
    }
    let direct = store
        .search_v2(&SearchRequestV2 {
            scope: project(&fixture.read_project),
            ..req.clone()
        })
        .await
        .unwrap();
    let ids: Vec<_> = direct.items.iter().map(|i| i.record.id.as_str()).collect();
    assert!(
        ids.contains(&"same-family-specific"),
        "a correctly seeded source must be searchable: {ids:?}"
    );
    for forbidden in [
        "private-result",
        "other-namespace",
        "private-workspace",
        "pending-result",
    ] {
        assert!(!ids.contains(&forbidden));
    }
    let rust_only = store
        .search_v2(&SearchRequestV2 {
            query: "Rust".into(),
            ..req
        })
        .await
        .unwrap();
    assert_eq!(
        rust_only.items[0].record.id, "rust-only",
        "old lexical matching has no entity/symptom gate"
    );
    assert!(
        !direct.items[0].reasons.is_empty(),
        "legacy reasons exist but have no case provenance"
    );
}

#[tokio::test]
async fn assist_read_snapshot_stays_on_one_wal_version_until_reopened() {
    use xuanling_memory::{ToolErrorCode, store::AssistReadSnapshot};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("memory.db");
    let store = MemoryStore::open(&path, 1000).await.unwrap();
    let mut before = AssistReadSnapshot::open(&path).await.unwrap();
    let scope = project("project-a");
    store
        .candidate_create(&CandidateCreateRequest {
            proposal_id: "new-record".into(),
            idempotency_key: "create-new-record".into(),
            proposer_id: "operator".into(),
            namespace: "ns".into(),
            scope: scope.clone(),
            payload: MemoryPayload {
                kind: MemoryKind::Solution,
                title: None,
                content: "test observation".into(),
                summary: None,
                tags: vec![],
                applicability: Default::default(),
                pinned: false,
            },
        })
        .await
        .unwrap();
    store
        .review(&ReviewRequest {
            idempotency_key: "approve-new-record".into(),
            reviewer_id: "operator".into(),
            namespace: "ns".into(),
            scope: scope.clone(),
            proposal_id: "new-record".into(),
            decision: ReviewDecision::Approve,
            expected_proposal_revision: 1,
            comment: None,
        })
        .await
        .unwrap();
    assert!(
        before
            .version_hash("ns", &scope, "new-record", 1)
            .await
            .unwrap()
            .is_none()
    );
    let mut after = AssistReadSnapshot::open(&path).await.unwrap();
    assert!(
        after
            .version_hash("ns", &scope, "new-record", 1)
            .await
            .unwrap()
            .is_some()
    );
    drop((before, after));

    sqlx::query("UPDATE memory_schema_meta SET value = '3' WHERE key = 'schema_version'")
        .execute(store.pool())
        .await
        .unwrap();
    let Err(error) = AssistReadSnapshot::open(&path).await else {
        panic!("future schema admitted")
    };
    assert_eq!(error.code, ToolErrorCode::Unsupported);
    let version: String =
        sqlx::query_scalar("SELECT value FROM memory_schema_meta WHERE key = 'schema_version'")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(version, "3");
}

#[test]
fn assist_sample_case_taxonomy_fixture_is_a_valid_taxonomy() {
    use xuanling_memory::assist_case::CaseTaxonomy;

    // The hardware vocabulary is only a recall fixture, not a production schema.
    let taxonomy: CaseTaxonomy =
        serde_json::from_str(include_str!("../fixtures/case-taxonomy-hardware.json")).unwrap();
    assert!(taxonomy.is_valid());
    assert_eq!(taxonomy.current_entity, "s31");
    let legacy = r#"{"current_board":"s31","boards":[{"id":"s31"}],"symptoms":[]}"#;
    assert!(serde_json::from_str::<CaseTaxonomy>(legacy).is_err());
}
