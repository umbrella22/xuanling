use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Peer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u32,
}

impl Peer {
    fn start(option: &str, path: &Path) -> (Self, Value) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_xuanling-mcp"))
            .arg(option)
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut peer = Self {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            id: 0,
        };
        let info = peer.rpc(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05", "capabilities": {},
                "clientInfo": {"name": "assist-test", "version": "1"}
            }),
        );
        assert!(info.get("result").is_some(), "{info}");
        writeln!(
            peer.input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        (peer, info)
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.input,
            "{}",
            json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params})
        )
        .unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(
                self.output.read_line(&mut line).unwrap(),
                0,
                "EOF before {method}"
            );
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == self.id {
                return response;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.rpc("tools/call", json!({"name": name, "arguments": arguments}))
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn data(response: Value) -> Value {
    assert_ne!(response["result"]["isError"], true, "{response}");
    assert!(
        response["result"]["structuredContent"].is_object(),
        "{response}"
    );
    response["result"]["structuredContent"].clone()
}

fn legacy_seed(
    peer: &mut Peer,
    namespace: &str,
    scope: &Value,
    id: &str,
    payload: Value,
    approve: bool,
) {
    let created = data(peer.call(
        "memory_candidate_create",
        json!({
            "proposal_id":id,"idempotency_key":format!("seed-{id}"),"proposer_id":"operator",
            "namespace": namespace,"scope":scope,"payload":payload
        }),
    ));
    assert_eq!(created["status"], "pending");
    if approve {
        let reviewed = data(peer.call("memory_review", json!({
            "proposal_id":id,"idempotency_key":format!("review-{id}"),"reviewer_id":"operator",
            "namespace":namespace,"scope":scope,"expected_proposal_revision":1,"decision":"approve"
        })));
        assert_eq!(reviewed["status"], "approved");
    }
}

#[test]
fn assist_baseline_legacy_read_creates_database_and_two_creates_keep_two_heads() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("fresh/sub/memory.db");
    let (mut legacy, _) = Peer::start("--memory-db", &db);
    assert!(!db.exists());
    let scope = json!({"type":"project", "project_id":"project-b"});
    let query = json!({"namespace":"synthetic-n", "scope":scope,"query":"minimum api","candidate_limit":30,"limit":10});
    assert_eq!(
        data(legacy.call("memory_search", query.clone()))["items"],
        json!([])
    );
    assert!(db.is_file(), "legacy read opens a writable database");
    for api in [20, 26] {
        legacy_seed(
            &mut legacy,
            "synthetic-n",
            &scope,
            &format!("api-{api}"),
            json!({
                "kind":"fact","content":format!("minimum api {api}"),"tags":["xl:decision:min-api"]
            }),
            true,
        );
    }
    let (mut second, _) = Peer::start("--memory-db", &db);
    let matches = data(second.call("memory_search", query));
    assert_eq!(matches["items"].as_array().unwrap().len(), 2);
    for api in [20, 26] {
        let record = data(second.call(
            "memory_get",
            json!({
                "namespace":"synthetic-n","scope":scope,"record_id":format!("api-{api}")
            }),
        ));
        assert_eq!(record["revision"], 1);
        assert_eq!(record["status"], "active");
    }
}

fn binding(db: &Path) -> Value {
    json!({
        "version":1, "mode":"agent", "namespace":"synthetic-n", "project_id":"project-b",
        "database":db, "generation":1,
        "read_scopes":[{"type":"project","project_id":"project-a"}]
    })
}

fn tool_names(peer: &mut Peer) -> Vec<String> {
    let result = peer.rpc("tools/list", json!({}));
    result["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn write_binding(path: &Path, cfg: &Value) {
    // A fresh file is used so an in-flight reader sees an entire generation.
    let staging = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    serde_json::to_writer(staging.as_file(), cfg).unwrap();
    staging.persist(path).unwrap();
}

fn error_code(response: &Value) -> Option<&str> {
    response["result"]["structuredContent"]["code"].as_str()
}

#[test]
fn assist_agent_discovery_and_dispatch_enforce_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.json");
    let db = tmp.path().join("memory.db");
    let mut cfg = binding(&db);
    write_binding(&cfg_path, &cfg);
    let (mut agent, info) = Peer::start("--memory-assist-config", &cfg_path);
    assert_eq!(
        info["result"]["_meta"]["xuanling.memory_assist_version"],
        "1"
    );
    assert_eq!(
        tool_names(&mut agent),
        ["memory_assist_search", "memory_assist_get"]
    );
    for name in [
        "memory_search",
        "memory_review",
        "memory_candidate_list",
        "system_info",
        "memory_assist_review",
    ] {
        assert_eq!(agent.call(name, json!({}))["error"]["code"], -32602);
    }
    assert_eq!(
        agent.call(
            "memory_assist_search",
            json!({"symptom":"stripes", "namespace":"private"})
        )["error"]["code"],
        -32602
    );
    let lookup = |project: &str, id: &str| json!({"scope":{"type":"project","project_id":project},"record_id":id,"revision":1});
    let forbidden = agent.call("memory_assist_get", lookup("private", "secret-record"));
    assert_eq!(error_code(&forbidden), Some("outside_capability"));
    let missing = agent.call("memory_assist_get", lookup("private", "unknown-record"));
    assert_eq!(forbidden["result"], missing["result"]);
    let allowed = agent.call("memory_assist_get", lookup("project-a", "record"));
    assert_ne!(error_code(&allowed), Some("outside_capability"));

    cfg["generation"] = json!(2);
    cfg["read_scopes"] = json!([]);
    write_binding(&cfg_path, &cfg);
    assert_eq!(
        error_code(&agent.call("memory_assist_get", lookup("project-a", "record"))),
        Some("outside_capability")
    );
    cfg["generation"] = json!(1);
    cfg["read_scopes"] = json!([{"type":"project","project_id":"project-a"}]);
    write_binding(&cfg_path, &cfg);
    assert!(tool_names(&mut agent).is_empty());
    assert_eq!(
        data(agent.call("memory_assist_search", json!({"symptom":"stripes"})))["items"],
        json!([])
    );
    assert!(!db.exists());
}

#[test]
fn assist_cli_rejects_mixed_and_unbound_launches() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("absent.json");
    let db = tmp.path().join("absent.db");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xuanling-mcp"))
            .arg("--memory-assist-config")
            .arg(&config)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert!(!run(&[]).status.success());
    write_binding(&config, &binding(&db));
    for args in [
        vec!["--tool-profile", "all"],
        vec!["--memory-db", "ignored.db"],
        vec!["memory", "rebuild-index"],
    ] {
        let output = run(&args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    assert!(!db.exists());
}

#[test]
fn assist_readonly_missing_db_and_exact_wal_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("binding.json");
    let db = tmp.path().join("not-created-by-reader/memory.db");
    write_binding(&config_path, &binding(&db));
    let (mut agent, _) = Peer::start("--memory-assist-config", &config_path);
    let missing = agent.call("memory_assist_search", json!({"symptom":"stripes"}));
    assert_eq!(error_code(&missing), Some("not_found"));
    assert!(!db.parent().unwrap().exists());
    let (mut writer, _) = Peer::start("--memory-db", &db);
    let source = json!({"type":"project","project_id":"project-a"});
    legacy_seed(
        &mut writer,
        "synthetic-n",
        &source,
        "source",
        json!({
            "kind":"solution","content":"B2 symptom"
        }),
        true,
    );
    legacy_seed(
        &mut writer,
        "other-n",
        &source,
        "private",
        json!({
            "kind":"solution","content":"private namespace canary"
        }),
        true,
    );
    let bytes = std::fs::read(&db).unwrap();
    let wal = db.with_file_name("memory.db-wal");
    let wal_bytes = std::fs::read(&wal).unwrap();
    assert!(!wal_bytes.is_empty());
    let lookup = |id: &str| json!({"scope":source,"record_id":id,"revision":1});
    let exact = data(agent.call("memory_assist_get", lookup("source")));
    assert_eq!(exact["item"]["record_id"], "source");
    assert_eq!(exact["item"]["revision"], 1);
    assert_eq!(exact["item"]["content_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        data(agent.call("memory_assist_get", lookup("private")))["item"],
        Value::Null
    );
    drop(agent);
    let (mut restarted, _) = Peer::start("--memory-assist-config", &config_path);
    assert_eq!(
        exact,
        data(restarted.call("memory_assist_get", lookup("source")))
    );
    assert_eq!(std::fs::read(&db).unwrap(), bytes);
    assert_eq!(std::fs::read(wal).unwrap(), wal_bytes);
}

fn hardware() -> Value {
    json!({
        "current_board":"s31",
        "boards":[
            {"id":"s31","chip_family":"test-f","similar_group":"test-panel"},
            {"id":"b2","chip_family":"test-f"},
            {"id":"r2","similar_group":"test-panel"},
            {"id":"q3","chip_family":"test-other"}
        ],
        "symptoms":[
            {"id":"horizontal-stripes","aliases":["横纹"],"generic_aliases":["花屏"]},
            {"id":"dropped-frames","aliases":["掉帧"]},
            {"id":"boot-black","aliases":["启动黑屏"]}
        ],
        "conditions":[{"id":"partial-refresh","aliases":["局刷"]},{"id":"full-refresh-ok","aliases":["全刷正常"]}],
        "checks":[{"id":"dma-input","aliases":["检查 DMA 输入"]},{"id":"refresh-queue","aliases":["检查刷新队列"]},{"id":"reset-line","aliases":["检查复位"]}]
    })
}

const CORPUS: &str =
    include_str!("../../../xuanling-memory/tests/fixtures/authorized-recall-v1.json");

fn seed_case_corpus(writer: &mut Peer) -> Value {
    let fixture: Value = serde_json::from_str(CORPUS).unwrap();
    for record in fixture["records"].as_array().unwrap() {
        let scope = if let Some(workspace) = record["workspace"].as_str() {
            json!({"type":"workspace","project_id":record["project"],"workspace_id":workspace})
        } else {
            json!({"type":"project","project_id":record["project"]})
        };
        let namespace = record["namespace"]
            .as_str()
            .unwrap_or_else(|| fixture["namespace"].as_str().unwrap());
        legacy_seed(
            writer,
            namespace,
            &scope,
            record["id"].as_str().unwrap(),
            json!({
                "kind":"solution","title":record["title"],"content":record["body"],"tags":record["tags"]
            }),
            record["pending"] != true,
        );
    }
    fixture
}

#[test]
fn assist_active_case_search_checks_family_board_group_and_legacy_aliases() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("binding.json");
    let db = tmp.path().join("memory.db");
    let (mut writer, _) = Peer::start("--memory-db", &db);
    seed_case_corpus(&mut writer);
    let mut cfg = binding(&db);
    cfg["hardware"] = hardware();
    write_binding(&config_path, &cfg);
    let (mut agent, _) = Peer::start("--memory-assist-config", &config_path);
    let results = |agent: &mut Peer, query: &str| {
        data(agent.call(
            "memory_assist_search",
            json!({"symptom":query,"mode":"automatic"}),
        ))
    };
    let comparable = results(&mut agent, "局刷横纹");
    let ids: Vec<_> = comparable["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["record_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&"same-family-specific"));
    assert!(
        ids.iter()
            .all(|id| ["same-family-specific", "same-board-generic"].contains(id))
    );
    assert_eq!(
        results(&mut agent, "掉帧")["items"][0]["record_id"],
        "similar-board"
    );
    let legacy = results(&mut agent, "启动黑屏");
    assert_eq!(legacy["items"].as_array().unwrap().len(), 1);
    assert_eq!(legacy["items"][0]["record_id"], "legacy-board");
    assert_eq!(legacy["items"][0]["checks"], json!(["reset-line"]));
    assert_eq!(results(&mut agent, "Rust")["items"], json!([]));
}

#[test]
fn assist_conditions_outrank_generic_board_and_results_keep_original_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let config_path = tmp.path().join("binding.json");
    let db = tmp.path().join("memory.db");
    let (mut writer, _) = Peer::start("--memory-db", &db);
    let fixture = seed_case_corpus(&mut writer);
    let source = json!({"type":"project","project_id":"project-a"});
    let not_project = json!({"type":"project","project_id":"project-private"});
    for n in 0..68 {
        let scope = if n % 2 == 0 { &source } else { &not_project };
        legacy_seed(
            &mut writer,
            "synthetic-n",
            scope,
            &format!("noise-{n:02}"),
            json!({
                "kind":"solution","content":format!("Q3 局刷横纹 synthetic noise {n:02}"),"tags":["xl:board:q3","xl:symptom:horizontal-stripes"]
            }),
            true,
        );
    }
    legacy_seed(
        &mut writer,
        "synthetic-n",
        &source,
        "archive-me",
        json!({
            "kind":"solution","content":"B2 局刷横纹 fixture-token-canary /private/canary.log",
            "tags":["xl:board:b2","xl:symptom:horizontal-stripes","xl:condition:partial-refresh","xl:condition:full-refresh-ok","xl:check:dma-input"]
        }),
        true,
    );
    let mut cfg = binding(&db);
    cfg["hardware"] = hardware();
    write_binding(&config_path, &cfg);
    let (mut agent, _) = Peer::start("--memory-assist-config", &config_path);
    let args =
        json!({"symptom":"局刷横纹", "conditions": fixture["conditions"],"mode":"automatic"});
    let first = data(agent.call("memory_assist_search", args.clone()));
    assert_eq!(first["items"][0]["record_id"], "archive-me");
    assert!(!first.to_string().contains("canary"));
    data(writer.call("memory_candidate_archive", json!({
        "namespace":"synthetic-n","scope":source,"proposal_id":"archive-op","proposer_id":"operator","idempotency_key":"propose-archive",
        "target_record_id":"archive-me","target_revision":1
    })));
    data(writer.call("memory_review", json!({
        "namespace":"synthetic-n","scope":source,"proposal_id":"archive-op","reviewer_id":"operator","idempotency_key":"review-archive",
        "expected_proposal_revision":1,"decision":"approve"
    })));
    let data_before = std::fs::read(&db).unwrap();
    let result = data(agent.call("memory_assist_search", args.clone()));
    let ids: Vec<_> = result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["record_id"].clone())
        .collect();
    assert_eq!(
        ids,
        fixture["expected_order"].as_array().unwrap().as_slice()
    );
    assert_eq!(result["items"][0]["observed_board"], "b2");
    assert_eq!(result["items"][0]["hardware_match"], "same_chip_family");
    assert_eq!(result["items"][0]["matching_condition_count"], 2);
    assert_eq!(result["items"][0]["current_board_verification"], "pending");
    assert_eq!(result["items"][0]["scope"], source);
    assert_eq!(result["items"][0]["checks"], json!(["dma-input"]));
    assert_eq!(result["items"][1]["symptom_match"], "generic_same_board");
    let source_ref = &result["items"][0];
    let lookup_args = json!({"scope":source_ref["scope"],"revision":source_ref["revision"],"record_id":source_ref["record_id"]});
    let referenced = data(agent.call("memory_assist_get", lookup_args.clone()));
    assert_eq!(
        referenced["item"]["content_sha256"],
        source_ref["content_sha256"]
    );
    for _ in 0..3 {
        assert_eq!(
            result,
            data(agent.call("memory_assist_search", args.clone()))
        );
    }
    assert_eq!(std::fs::read(&db).unwrap(), data_before);
    cfg["generation"] = json!(2);
    cfg["read_scopes"] = json!([]);
    write_binding(&config_path, &cfg);
    assert_eq!(
        error_code(&agent.call("memory_assist_get", lookup_args)),
        Some("outside_capability")
    );
    let filtered = data(agent.call("memory_assist_search", args));
    assert_eq!(filtered["items"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["items"][0]["record_id"], "same-board-generic");
}

fn control_config(db: &Path) -> Value {
    let mut config = binding(db);
    config["mode"] = json!("control");
    config["actor_id"] = json!("synthetic-human");
    config["hardware"] = hardware();
    config
}

fn decision_proposal(id: &str, old: &str, revision: u64, after: &str) -> Value {
    json!({
        "operation":"decision_replace", "proposal_id":id, "idempotency_key":format!("propose-{id}"),
        "topic":"minimum-api", "value":after, "user_quote":format!("最低 API 改为 {after}"),
        "target_record_id":old, "target_revision":revision
    })
}

#[test]
fn assist_control_proposes_decision_and_independent_observation() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("memory.db");
    let config = tmp.path().join("control.json");
    let (mut writer, _) = Peer::start("--memory-db", &db);
    let project = json!({"type":"project", "project_id":"project-b"});
    let source = json!({"type":"project", "project_id":"project-a"});
    legacy_seed(
        &mut writer,
        "synthetic-n",
        &project,
        "minimum-api",
        json!({
            "kind":"fact", "content":"Minimum API 20", "tags":["xl:decision:minimum-api","xl:value:20"]
        }),
        true,
    );
    legacy_seed(
        &mut writer,
        "synthetic-n",
        &source,
        "b2-source",
        json!({
            "kind":"solution", "content":"B2 reported horizontal stripes", "tags":["xl:board:b2"]
        }),
        true,
    );
    write_binding(&config, &control_config(&db));
    let (mut control, _) = Peer::start("--memory-assist-config", &config);
    assert!(!tool_names(&mut control).contains(&"memory_search".to_owned()));
    let req = decision_proposal("p26", "minimum-api", 1, "26");
    let pending = data(control.call("memory_assist_propose", req.clone()));
    assert_eq!(pending["before"], "20");
    assert_eq!(pending["after"], "26");
    assert_eq!(pending["evidence_kind"], "user_decision");
    assert_eq!(pending["proposal"]["proposer_id"], "synthetic-human");
    assert_eq!(pending["proposal"]["scope"], project);
    assert_eq!(pending["proposal"]["target_revision"], 1);
    assert_eq!(pending["proposal"]["status"], "pending");
    assert_eq!(data(control.call("memory_assist_propose", req)), pending);
    let no_evidence = json!({"operation":"decision_create","proposal_id":"ambiguous","idempotency_key":"ambiguous","topic":"other","value":"x"});
    assert_eq!(
        error_code(&control.call("memory_assist_propose", no_evidence)),
        Some("invalid_input")
    );
    let wrong_scope = decision_proposal("forbidden", "b2-source", 1, "26");
    assert_eq!(
        error_code(&control.call("memory_assist_propose", wrong_scope)),
        Some("not_found")
    );
    let obs = data(control.call("memory_assist_propose", json!({
        "operation":"observation_create", "proposal_id":"s31-check", "idempotency_key":"s31-observation",
        "observation": {"symptom":"horizontal-stripes", "conditions":["partial-refresh"],"checks":["dma-input"],
            "evidence_note":"synthetic operator observed S31 partial refresh result",
            "source":{"scope":source,"record_id":"b2-source","revision":1}}
    })));
    assert_eq!(obs["source_status"], "source_record");
    assert_eq!(obs["proposal"]["scope"], project);
    assert_eq!(obs["proposal"]["target_record_id"], Value::Null);
    assert!(
        obs["proposal"]["payload"]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("xl:board:s31"))
    );
    let original = data(writer.call(
        "memory_get",
        json!({"namespace":"synthetic-n","scope":source,"record_id":"b2-source"}),
    ));
    assert_eq!(original["revision"], 1);
    let old = data(writer.call(
        "memory_get",
        json!({"namespace":"synthetic-n","scope":project,"record_id":"minimum-api"}),
    ));
    assert_eq!(old["content"], "Minimum API 20");
}

#[test]
fn assist_control_review_replaces_only_bound_head_and_preserves_history() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("memory.db");
    let config = tmp.path().join("control.json");
    let agent_config = tmp.path().join("agent.json");
    let (mut legacy, _) = Peer::start("--memory-db", &db);
    let scope = json!({"type":"project", "project_id":"project-b"});
    legacy_seed(
        &mut legacy,
        "synthetic-n",
        &scope,
        "min-api",
        json!({
            "kind":"fact", "content":"Minimum API 20", "tags":["xl:decision:minimum-api","xl:value:20"]
        }),
        true,
    );
    write_binding(&config, &control_config(&db));
    write_binding(&agent_config, &binding(&db));
    let (mut control, _) = Peer::start("--memory-assist-config", &config);
    let (mut agent, _) = Peer::start("--memory-assist-config", &agent_config);
    assert_eq!(
        tool_names(&mut control),
        ["memory_assist_propose", "memory_assist_review"]
    );
    for (id, value) in [("p26", "26"), ("p27", "27"), ("denied", "25")] {
        assert_eq!(
            data(control.call(
                "memory_assist_propose",
                decision_proposal(id, "min-api", 1, value)
            ))["proposal"]["status"],
            "pending"
        );
    }
    let args = |id: &str, decision: &str| {
        json!({
            "proposal_id":id,"decision":decision,"expected_proposal_revision":1,"idempotency_key":format!("confirm-{id}")
        })
    };
    assert_eq!(
        data(control.call("memory_assist_review", args("denied", "reject")))["status"],
        "rejected"
    );
    assert_eq!(
        agent.call("memory_assist_review", args("p26", "approve"))["error"]["code"],
        -32602
    );
    let get = |rev| json!({"scope":scope,"record_id":"min-api","revision":rev});
    assert_eq!(
        data(agent.call("memory_assist_get", get(2)))["item"],
        Value::Null
    );
    let first = data(control.call("memory_assist_review", args("p26", "approve")));
    assert_eq!(first["status"], "approved");
    assert_eq!(first["review"]["applied_record_revision"], 2);
    assert_eq!(first["review"]["reviewer_id"], "synthetic-human");
    assert_eq!(
        first,
        data(control.call("memory_assist_review", args("p26", "approve")))
    );
    assert_eq!(
        error_code(&control.call("memory_assist_review", args("p26", "reject"))),
        Some("conflict")
    );
    assert_eq!(
        error_code(&control.call("memory_assist_review", args("p27", "approve"))),
        Some("conflict")
    );
    for (rev, value) in [(1, "20"), (2, "26")] {
        let entry = data(agent.call("memory_assist_get", get(rev)));
        assert_eq!(entry["item"]["decision"]["value"], value);
        assert_eq!(entry["item"]["record_id"], "min-api");
        assert_eq!(entry["item"]["revision"], rev);
    }
    let head = data(legacy.call(
        "memory_get",
        json!({"namespace":"synthetic-n","scope":scope,"record_id":"min-api"}),
    ));
    assert_eq!(head["revision"], 2);
    assert!(!head["content"].as_str().unwrap().contains("20"));
    let stale = data(legacy.call(
        "memory_candidate_get",
        json!({"namespace":"synthetic-n","scope":scope,"proposal_id":"p27"}),
    ));
    assert_eq!(stale["status"], "pending");
}
