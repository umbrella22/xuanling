//! Contract C-01: versioned message schema.

use serde_json::{Value, json};
use xuanling_peer::ErrorCode;
use xuanling_peer::schema::{Draft, Kind, MESSAGE_SCHEMA, Message, canonical_json};

const FIXTURE: &str = include_str!("../contracts/message-v1.json");
const SENTINEL: &str = "SENTINEL-BODY-7f3a9c";

fn fixture_value() -> Value {
    serde_json::from_str(FIXTURE).expect("fixture is JSON")
}

fn with(mut value: Value, key: &str, field: Value) -> String {
    value
        .as_object_mut()
        .expect("object")
        .insert(key.to_string(), field);
    value.to_string()
}

fn draft(body: &str) -> Draft {
    Draft {
        from: "alice".into(),
        to: "bob".into(),
        kind: Some(Kind::Question),
        title: "A question".into(),
        body: body.into(),
        refs: vec!["README.md".into()],
        in_reply_to: None,
    }
}

#[test]
fn roundtrip_fixture() {
    let message = Message::from_json(FIXTURE).expect("fixture parses");
    assert_eq!(message.schema, MESSAGE_SCHEMA);
    assert_eq!(message.kind, Kind::Handoff);
    assert_eq!(message.from, "alice");
    assert_eq!(message.to, "bob");
    assert_eq!(message.refs.len(), 2);
    assert!(message.in_reply_to.is_some());
    let again = Message::from_json(&message.to_canonical_json()).expect("canonical parses");
    assert_eq!(again, message);
}

#[test]
fn fixture_matches_canonical() {
    let message = Message::from_json(FIXTURE).expect("fixture parses");
    let canonical = message.to_canonical_json();
    assert_eq!(canonical, canonical_json(&fixture_value()));
    assert!(!canonical.contains('\n') || canonical.contains("\\n"));
    assert!(
        canonical.starts_with("{\"body\":"),
        "keys sorted: {canonical}"
    );
}

#[test]
fn canonical_sorts_nested_keys() {
    let value = json!({"b": 1, "a": {"z": [true, null], "y": "x"}});
    assert_eq!(
        canonical_json(&value),
        r#"{"a":{"y":"x","z":[true,null]},"b":1}"#
    );
}

#[test]
fn rejects_unknown_field() {
    let error = Message::from_json(&with(fixture_value(), "exec", json!("rm -rf /")))
        .expect_err("unknown field rejected");
    assert_eq!(error.code, ErrorCode::InvalidMessage);
    assert_eq!(error.details.get("field"), Some(&json!("exec")));
}

#[test]
fn rejects_unknown_schema() {
    let error = Message::from_json(&with(
        fixture_value(),
        "schema",
        json!("xuanling.peer.message/2"),
    ))
    .expect_err("unknown schema rejected");
    assert_eq!(error.code, ErrorCode::UnsupportedSchema);
}

#[test]
fn rejects_unknown_kind() {
    let error = Message::from_json(&with(fixture_value(), "kind", json!("exec")))
        .expect_err("unknown kind rejected");
    assert_eq!(error.code, ErrorCode::InvalidMessage);
    assert_eq!(error.details.get("field"), Some(&json!("kind")));
}

#[test]
fn rejects_empty_title() {
    for (field, value) in [
        ("title", json!("   ")),
        ("from", json!("")),
        ("to", json!("")),
    ] {
        let error = Message::from_json(&with(fixture_value(), field, value))
            .expect_err("empty field rejected");
        assert_eq!(error.code, ErrorCode::InvalidMessage, "{field}");
        assert_eq!(error.details.get("field"), Some(&json!(field)));
    }
}

#[test]
fn rejects_bad_ids_and_timestamps() {
    for (field, value) in [
        ("id", json!("not-a-uuid")),
        ("id", json!("9b2f1c1e-8a4d-4f5e-9c3b-1a2b3c4d5e6f")),
        ("id", json!("0193F2A4-7C1E-7A3B-9F10-2B6C8D4E5F60")),
        ("in_reply_to", json!("nope")),
        ("created_at", json!("2026-11-25T23:30:00+08:00")),
        ("created_at", json!("yesterday")),
        ("from", json!("alice bob")),
    ] {
        let error = Message::from_json(&with(fixture_value(), field, value.clone()))
            .expect_err("invalid field rejected");
        assert_eq!(error.code, ErrorCode::InvalidMessage, "{field}={value}");
        assert_eq!(error.details.get("field"), Some(&json!(field)));
    }
}

#[test]
fn body_is_opaque() {
    let body = "{\"jsonrpc\":\"2.0\"}\u{0}\u{1b}[31m\r\n$(touch /tmp/x) 中文 🦀 \u{202e}";
    let message = Message::new(draft(body)).expect("draft builds");
    assert_eq!(message.body, body);
    let again = Message::from_json(&message.to_canonical_json()).expect("parses");
    assert_eq!(again.body.as_bytes(), body.as_bytes());
}

#[test]
fn new_generates_v7_id_and_utc_timestamp() {
    let message = Message::new(draft("hello")).expect("draft builds");
    assert_eq!(message.schema, MESSAGE_SCHEMA);
    assert_eq!(message.id.as_bytes()[14], b'7', "uuid v7: {}", message.id);
    assert!(message.created_at.ends_with('Z'), "{}", message.created_at);
    message.validate().expect("valid");
    let missing_kind = Draft {
        kind: None,
        ..draft("x")
    };
    assert_eq!(
        Message::new(missing_kind).expect_err("kind required").code,
        ErrorCode::InvalidMessage
    );
}

#[test]
fn error_display_has_no_body() {
    let base = with(fixture_value(), "body", json!(SENTINEL));
    let base: Value = serde_json::from_str(&base).expect("json");
    let cases = [
        with(base.clone(), "kind", json!("exec")),
        with(base.clone(), "extra", json!(SENTINEL)),
        with(base.clone(), "title", json!({ "nested": SENTINEL })),
        with(base.clone(), "refs", json!([SENTINEL, 1])),
        with(base.clone(), "schema", json!(SENTINEL)),
        format!("{{\"body\":\"{SENTINEL}\""),
    ];
    for case in cases {
        let error = Message::from_json(&case).expect_err("rejected");
        let rendered = format!("{error} {}", error.to_json());
        assert!(!rendered.contains(SENTINEL), "leaked body: {rendered}");
    }
}
