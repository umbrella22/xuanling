//! Shared helpers for the xuanling-peer integration tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use xuanling_peer::datadir::DataDir;
use xuanling_peer::log::{Event, LogStore};
use xuanling_peer::mailbox::Mailbox;
use xuanling_peer::schema::{Draft, Kind, Message};

pub const BODY_SENTINEL: &str = "BODY-SENTINEL-7f3a";
pub const REF_SENTINEL: &str = "REF-SENTINEL-91c2";

pub fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_xuanling-peer"))
}

/// Run the real binary with `args`.
pub fn peer(args: &[&str]) -> Output {
    Command::new(exe())
        .args(args)
        .output()
        .expect("run xuanling-peer")
}

pub fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf-8 path")
}

/// Run `xuanling-peer <command> --data-dir <dir> <rest...>`.
pub fn peer_in(dir: &Path, command: &[&str], rest: &[&str]) -> Output {
    let mut args: Vec<&str> = command.to_vec();
    args.extend(["--data-dir", path_str(dir)]);
    args.extend(rest);
    peer(&args)
}

pub fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

pub fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf-8 stderr")
}

/// The single JSON line printed on stdout.
pub fn json_stdout(output: &Output) -> Value {
    let text = stdout(output);
    assert_eq!(text.lines().count(), 1, "one stdout line: {text:?}");
    serde_json::from_str(text.trim_end()).unwrap_or_else(|_| panic!("stdout is JSON: {text}"))
}

/// The single JSON line printed on stderr.
pub fn json_stderr(output: &Output) -> Value {
    let text = stderr(output);
    let line = text.lines().last().expect("stderr line");
    serde_json::from_str(line).unwrap_or_else(|_| panic!("stderr is JSON: {text}"))
}

pub fn assert_ok(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "exit {:?}; stderr: {}",
        output.status,
        stderr(output)
    );
    json_stdout(output)
}

pub fn assert_err(output: &Output, code: &str) -> Value {
    assert!(!output.status.success(), "expected failure, got success");
    let value = json_stderr(output);
    assert_eq!(value["code"], code, "{value}");
    value
}

/// A fresh data directory initialized as `name`.
pub fn init(name: &str) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join(name);
    Mailbox::init(DataDir::new(&dir), name).expect("init");
    (temp, dir)
}

pub fn message(from: &str, to: &str, kind: Kind, title: &str, body: &str) -> Message {
    Message::new(Draft {
        from: from.into(),
        to: to.into(),
        kind: Some(kind),
        title: title.into(),
        body: body.into(),
        refs: vec![REF_SENTINEL.into()],
        in_reply_to: None,
    })
    .expect("message")
}

/// Record a received message directly in the log (as `serve` would).
pub fn receive(dir: &Path, message: &Message) {
    LogStore::open(DataDir::new(dir))
        .expect("open log")
        .append(Event::Received {
            message: message.clone(),
        })
        .expect("append received");
}

pub fn receive_at(dir: &Path, message: &Message, at: &str) {
    LogStore::open(DataDir::new(dir))
        .expect("open log")
        .append_at(
            Event::Received {
                message: message.clone(),
            },
            at,
        )
        .expect("append received");
}

/// Flip one byte inside the first record so verification fails.
pub fn corrupt_log(dir: &Path) {
    let path = dir.join("log.jsonl");
    let text = std::fs::read_to_string(&path).expect("log");
    let tampered = text.replacen("\"seq\":1", "\"seq\":7", 1);
    assert_ne!(tampered, text, "tamper changed the log");
    std::fs::write(path, tampered).expect("write log");
}

pub fn log_text(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("log.jsonl")).unwrap_or_default()
}
