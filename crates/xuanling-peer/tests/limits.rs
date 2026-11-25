//! Contract C-03 (library layer): size, per-sender rate and inbox capacity.

mod support;

use serde_json::json;
use support::*;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use xuanling_peer::ErrorCode;
use xuanling_peer::config::Limits;
use xuanling_peer::datadir::DataDir;
use xuanling_peer::limits::{check_inbound, check_size};
use xuanling_peer::mailbox::Mailbox;
use xuanling_peer::schema::{Draft, Kind};

fn at(text: &str) -> OffsetDateTime {
    OffsetDateTime::parse(text, &Rfc3339).expect("timestamp")
}

fn fill_window(dir: &std::path::Path, from: &str, count: u32) {
    for second in 0..count {
        let message = message(from, "bob", Kind::Note, "tick", "x");
        receive_at(dir, &message, &format!("2026-11-25T15:00:{second:02}Z"));
    }
}

#[test]
fn too_large_rejected_before_log() {
    let (_temp, dir) = init("alice");
    let mailbox = Mailbox::open(DataDir::new(&dir)).expect("open");
    let before = log_text(&dir);
    let error = mailbox
        .compose(Draft {
            to: "bob".into(),
            kind: Some(Kind::Handoff),
            title: "big".into(),
            body: "a".repeat(65_537),
            ..Draft::default()
        })
        .expect_err("too large");
    assert_eq!(error.code, ErrorCode::MessageTooLarge);
    assert_eq!(error.details["limit"], json!(65_536));
    assert!(error.details["actual"].as_u64().expect("actual") > 65_537);
    assert_eq!(log_text(&dir), before, "nothing logged");

    let limits = Limits::default();
    check_size(65_536, &limits).expect("at the limit is fine");
    assert_eq!(
        check_size(65_537, &limits).expect_err("over").code,
        ErrorCode::MessageTooLarge
    );
}

#[test]
fn rate_limit_window_from_log() {
    let (_temp, dir) = init("bob");
    fill_window(&dir, "alice", 30);
    let mailbox = Mailbox::open(DataDir::new(&dir)).expect("open");
    let view = mailbox.view().expect("view");
    let limits = Limits::default();

    let error = check_inbound(&view, "alice", &limits, at("2026-11-25T15:00:30Z"))
        .expect_err("31st message in the window");
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert_eq!(error.details["retry_after_secs"], json!(30));

    check_inbound(&view, "carol", &limits, at("2026-11-25T15:00:30Z"))
        .expect("other senders have their own window");
    check_inbound(&view, "alice", &limits, at("2026-11-25T15:01:01Z")).expect("window slides");
}

#[test]
fn rate_limit_survives_restart() {
    let (_temp, dir) = init("bob");
    fill_window(&dir, "alice", 30);
    drop(Mailbox::open(DataDir::new(&dir)).expect("first open"));
    let reopened = Mailbox::open(DataDir::new(&dir)).expect("reopen");
    let view = reopened.view().expect("view");
    let error = check_inbound(
        &view,
        "alice",
        &Limits::default(),
        at("2026-11-25T15:00:45Z"),
    )
    .expect_err("window is replayed from the log");
    assert_eq!(error.code, ErrorCode::RateLimited);
    assert_eq!(error.details["retry_after_secs"], json!(15));
}

#[test]
fn inbox_full_until_ack() {
    let (_temp, dir) = init("bob");
    let limits = Limits {
        inbox_capacity: 2,
        ..Limits::default()
    };
    limits.save(&DataDir::new(&dir)).expect("save config");
    let first = message("alice", "bob", Kind::Question, "one", "1");
    receive(&dir, &first);
    receive(&dir, &message("alice", "bob", Kind::Question, "two", "2"));

    let mailbox = Mailbox::open(DataDir::new(&dir)).expect("open");
    let limits = mailbox.limits().expect("limits");
    assert_eq!(limits.inbox_capacity, 2);
    let now = OffsetDateTime::now_utc();
    let error = check_inbound(&mailbox.view().expect("view"), "carol", &limits, now)
        .expect_err("inbox full");
    assert_eq!(error.code, ErrorCode::InboxFull);
    assert_eq!(error.details["capacity"], json!(2));

    mailbox
        .read(&first.id)
        .expect("read does not release capacity");
    assert_eq!(
        check_inbound(&mailbox.view().expect("view"), "carol", &limits, now)
            .expect_err("still full")
            .code,
        ErrorCode::InboxFull
    );
    mailbox.ack(&first.id).expect("ack");
    check_inbound(&mailbox.view().expect("view"), "carol", &limits, now)
        .expect("ack released capacity");
}

#[test]
fn config_rejects_out_of_range_and_unknown_fields() {
    let (_temp, dir) = init("bob");
    for text in [
        r#"{"max_message_bytes": 0}"#,
        r#"{"max_message_bytes": 999999999}"#,
        r#"{"rate_per_sender": {"count": 0, "window_secs": 60}}"#,
        r#"{"inbox_capacity": 0}"#,
        r#"{"exec": "rm -rf /"}"#,
    ] {
        std::fs::write(dir.join("config.json"), text).expect("write config");
        let error = Limits::load(&DataDir::new(&dir)).expect_err(text);
        assert_eq!(error.code, ErrorCode::InvalidArgument, "{text}");
    }
    std::fs::write(dir.join("config.json"), r#"{"inbox_capacity": 5}"#).expect("write");
    let limits = Limits::load(&DataDir::new(&dir)).expect("partial config");
    assert_eq!(limits.inbox_capacity, 5);
    assert_eq!(limits.max_message_bytes, 65_536);
}
