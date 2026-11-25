//! Contract C-04: emergency stop.

mod support;

use support::*;
use xuanling_peer::ErrorCode;
use xuanling_peer::control;
use xuanling_peer::datadir::DataDir;
use xuanling_peer::mailbox::Mailbox;
use xuanling_peer::schema::{Draft, Kind};

fn draft() -> Draft {
    Draft {
        to: "bob".into(),
        kind: Some(Kind::Note),
        title: "hello".into(),
        body: "hi".into(),
        ..Draft::default()
    }
}

#[test]
fn stop_persists_and_blocks_send() {
    let (_temp, dir) = init("alice");
    let stopped = assert_ok(&peer_in(&dir, &["stop"], &["--reason", "drill"]));
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["already_stopped"], false);
    assert_eq!(stopped["audit"], "logged");
    assert!(dir.join("stop.json").exists());
    assert!(log_text(&dir).contains("\"type\":\"stopped\""));

    // A fresh process (and a fresh library handle) still sees the stop.
    let again = assert_ok(&peer_in(&dir, &["stop"], &[]));
    assert_eq!(again["already_stopped"], true);
    assert_eq!(again["reason"], "drill");
    let mailbox = Mailbox::open(DataDir::new(&dir)).expect("open");
    let error = mailbox.compose(draft()).expect_err("stopped");
    assert_eq!(error.code, ErrorCode::Stopped);
    assert_eq!(error.details["reason"], "drill");
    assert!(error.details.contains_key("since"));
}

#[test]
fn resume_is_explicit() {
    let (_temp, dir) = init("alice");
    assert_ok(&peer_in(&dir, &["stop"], &[]));
    for _ in 0..3 {
        let mailbox = Mailbox::open(DataDir::new(&dir)).expect("reopen");
        assert_eq!(
            mailbox.compose(draft()).expect_err("still stopped").code,
            ErrorCode::Stopped
        );
        assert_ok(&peer_in(&dir, &["verify"], &[]));
        assert!(dir.join("stop.json").exists(), "only resume clears stop");
    }

    let resumed = assert_ok(&peer_in(&dir, &["resume"], &[]));
    assert_eq!(resumed["stopped"], false);
    assert!(!dir.join("stop.json").exists());
    assert!(log_text(&dir).contains("\"type\":\"resumed\""));
    let mailbox = Mailbox::open(DataDir::new(&dir)).expect("open");
    mailbox.compose(draft()).expect("running again");

    let noop = peer_in(&dir, &["resume"], &[]);
    let value = assert_ok(&noop);
    assert_eq!(value["code"], "NOT_STOPPED");
    let resumed_events = log_text(&dir).matches("\"type\":\"resumed\"").count();
    assert_eq!(resumed_events, 1, "idempotent resume does not log");
}

#[test]
fn stop_works_with_corrupt_log() {
    let (_temp, dir) = init("alice");
    corrupt_log(&dir);
    let before = log_text(&dir);
    let stopped = assert_ok(&peer_in(&dir, &["stop"], &["--reason", "tamper"]));
    assert_eq!(stopped["stopped"], true);
    assert_eq!(stopped["audit"], "skipped");
    assert_eq!(stopped["audit_error"], "LOG_CORRUPT");
    assert!(dir.join("stop.json").exists());
    assert_eq!(log_text(&dir), before, "corrupt log is not touched");
    let error = control::ensure_running(&DataDir::new(&dir)).expect_err("stopped");
    assert_eq!(error.code, ErrorCode::Stopped);
}

#[test]
fn stop_works_while_log_is_locked() {
    let (_temp, dir) = init("alice");
    let data = DataDir::new(&dir);
    let _held = data.lock().expect("hold lock");
    let outcome = control::stop(&data, None).expect("stop despite lock");
    assert!(outcome.stopped);
    assert_eq!(outcome.audit_error, Some(ErrorCode::LockTimeout));
    assert!(control::state(&data).expect("state").is_some());
}

#[test]
fn unreadable_stop_file_counts_as_stopped() {
    let (_temp, dir) = init("alice");
    std::fs::write(dir.join("stop.json"), "not json").expect("write");
    let error = control::ensure_running(&DataDir::new(&dir)).expect_err("stopped");
    assert_eq!(error.code, ErrorCode::Stopped);
}

#[test]
fn stop_rejects_control_characters_in_reason() {
    let (_temp, dir) = init("alice");
    assert_err(
        &peer_in(&dir, &["stop"], &["--reason", "a\nb"]),
        "INVALID_ARGUMENT",
    );
    assert!(!dir.join("stop.json").exists());
}
