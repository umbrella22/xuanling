//! Contract C-02: hash-chained log and verify.

use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use xuanling_peer::ErrorCode;
use xuanling_peer::datadir::DataDir;
use xuanling_peer::log::{Event, GENESIS_PREV, LogStore, record_hash};
use xuanling_peer::schema::canonical_json;

const CHILD_ENV: &str = "XUANLING_PEER_LOG_CHILD_DIR";

fn store() -> (tempfile::TempDir, LogStore) {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = LogStore::open(DataDir::new(temp.path())).expect("open");
    (temp, store)
}

fn stopped(reason: &str) -> Event {
    Event::Stopped {
        reason: Some(reason.to_string()),
    }
}

fn append_three(store: &LogStore) {
    for reason in ["alpha-one", "bravo-two", "charlie-three"] {
        store.append(stopped(reason)).expect("append");
    }
}

fn log_text(store: &LogStore) -> String {
    std::fs::read_to_string(store.dir().log_path()).expect("read log")
}

fn write_log(store: &LogStore, text: &str) {
    std::fs::write(store.dir().log_path(), text).expect("write log");
}

fn lines(store: &LogStore) -> Vec<String> {
    log_text(store)
        .split_inclusive('\n')
        .map(str::to_string)
        .collect()
}

fn corrupt_kind(store: &LogStore) -> (String, u64) {
    let error = store.verify().expect_err("verify must fail");
    assert_eq!(error.code, ErrorCode::LogCorrupt, "{error}");
    let kind = error.details["kind"].as_str().expect("kind").to_string();
    let seq = error.details["seq"].as_u64().expect("seq");
    (kind, seq)
}

#[test]
fn chain_links_prev_hash() {
    let (_temp, store) = store();
    append_three(&store);
    let records = store.records().expect("records");
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].prev, GENESIS_PREV);
    assert_eq!(GENESIS_PREV.len(), 64);
    for (index, record) in records.iter().enumerate() {
        assert_eq!(record.seq, index as u64 + 1);
        assert_eq!(
            record.hash,
            record_hash(record.seq, &record.prev, &record.at, &record.event)
        );
        if index > 0 {
            assert_eq!(record.prev, records[index - 1].hash);
        }
    }
    let report = store.verify().expect("verify");
    assert!(report.ok);
    assert_eq!(report.records, 3);
    assert_eq!(report.head, records[2].hash);
    assert!(report.warnings.is_empty());
}

#[test]
fn hash_is_sha256_of_canonical_fields() {
    let (_temp, store) = store();
    let record = store.append(stopped("spec")).expect("append");
    let preimage = json!({
        "seq": record.seq,
        "prev": record.prev,
        "at": record.at,
        "event": serde_json::to_value(&record.event).expect("event json"),
    });
    let digest = Sha256::digest(canonical_json(&preimage).as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(record.hash, hex);
    let line = lines(&store).remove(0);
    let value: Value = serde_json::from_str(&line).expect("line json");
    assert_eq!(format!("{}\n", canonical_json(&value)), line);
    let head: Value =
        serde_json::from_str(&std::fs::read_to_string(store.dir().head_path()).expect("head"))
            .expect("head json");
    assert_eq!(head, json!({"seq": 1, "hash": record.hash}));
}

#[test]
fn detects_byte_flip() {
    let (_temp, store) = store();
    append_three(&store);
    let text = log_text(&store).replacen("bravo-two", "bravo-twp", 1);
    write_log(&store, &text);
    assert_eq!(corrupt_kind(&store), ("hash_mismatch".into(), 2));
}

#[test]
fn detects_non_canonical_whitespace() {
    let (_temp, store) = store();
    append_three(&store);
    let mut lines = lines(&store);
    lines[1] = lines[1].replacen('{', "{ ", 1);
    write_log(&store, &lines.concat());
    assert_eq!(corrupt_kind(&store), ("non_canonical".into(), 2));
}

#[test]
fn detects_middle_delete() {
    let (_temp, store) = store();
    append_three(&store);
    let mut lines = lines(&store);
    lines.remove(1);
    write_log(&store, &lines.concat());
    let (kind, seq) = corrupt_kind(&store);
    assert!(kind == "seq_gap" || kind == "prev_mismatch", "{kind}");
    assert_eq!(seq, 2);
}

#[test]
fn detects_reorder() {
    let (_temp, store) = store();
    append_three(&store);
    let mut lines = lines(&store);
    lines.swap(1, 2);
    write_log(&store, &lines.concat());
    let (kind, seq) = corrupt_kind(&store);
    assert!(kind == "seq_gap" || kind == "prev_mismatch", "{kind}");
    assert_eq!(seq, 2);
}

#[test]
fn detects_tail_truncation() {
    let (_temp, store) = store();
    append_three(&store);
    let mut lines = lines(&store);
    lines.pop();
    write_log(&store, &lines.concat());
    assert_eq!(corrupt_kind(&store), ("truncated".into(), 3));
}

#[test]
fn detects_torn_tail() {
    let (_temp, store) = store();
    append_three(&store);
    let text = log_text(&store);
    write_log(&store, &text[..text.len() - 5]);
    assert_eq!(corrupt_kind(&store), ("torn_tail".into(), 3));
}

#[test]
fn head_lag_is_warning_then_repaired() {
    let (_temp, store) = store();
    store.append(stopped("one")).expect("append");
    store.append(stopped("two")).expect("append");
    let head_before = std::fs::read(store.dir().head_path()).expect("head");
    store.append(stopped("three")).expect("append");
    std::fs::write(store.dir().head_path(), head_before).expect("roll back head");

    let report = store.verify().expect("lag is not corruption");
    assert!(report.ok);
    assert_eq!(report.records, 3);
    assert_eq!(report.warnings, vec!["head_lag".to_string()]);

    store.append(stopped("four")).expect("append repairs head");
    let report = store.verify().expect("verify");
    assert!(report.ok);
    assert_eq!(report.records, 4);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}

#[test]
fn append_refused_when_corrupt() {
    let (_temp, store) = store();
    append_three(&store);
    let tampered = log_text(&store).replacen("alpha-one", "alpha-0ne", 1);
    write_log(&store, &tampered);
    let error = store.append(stopped("four")).expect_err("append refused");
    assert_eq!(error.code, ErrorCode::LogCorrupt);
    assert_eq!(log_text(&store), tampered, "log must stay untouched");
}

#[test]
fn reopen_continues_chain() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = LogStore::open(DataDir::new(temp.path())).expect("open");
    first.append(stopped("one")).expect("append");
    let second_hash = first.append(stopped("two")).expect("append").hash;
    drop(first);

    let reopened = LogStore::open(DataDir::new(temp.path())).expect("reopen");
    let third = reopened.append(Event::Resumed).expect("append");
    assert_eq!(third.seq, 3);
    assert_eq!(third.prev, second_hash);
    assert_eq!(reopened.verify().expect("verify").records, 3);
}

#[test]
fn lock_times_out_while_held() {
    let (_temp, store) = store();
    let _held = store.dir().lock().expect("first lock");
    let error = store
        .dir()
        .lock_with_timeout(Duration::from_millis(100))
        .expect_err("second lock must time out");
    assert_eq!(error.code, ErrorCode::LockTimeout);
}

/// Child half of `concurrent_appends_serialize`; a no-op in normal runs.
#[test]
fn child_appender() {
    let Ok(dir) = std::env::var(CHILD_ENV) else {
        return;
    };
    let store = LogStore::open(DataDir::new(dir)).expect("child open");
    let pid = std::process::id();
    for index in 0..50 {
        store
            .append(Event::Read {
                id: format!("child-{pid}-{index}"),
            })
            .expect("child append");
    }
}

#[test]
fn concurrent_appends_serialize() {
    let (temp, store) = store();
    let exe = std::env::current_exe().expect("test binary");
    let children: Vec<_> = (0..2)
        .map(|_| {
            Command::new(&exe)
                .args(["--exact", "child_appender", "--test-threads=1", "--quiet"])
                .env(CHILD_ENV, temp.path())
                .spawn()
                .expect("spawn child")
        })
        .collect();
    for mut child in children {
        assert!(child.wait().expect("wait child").success());
    }
    let report = store.verify().expect("verify");
    assert!(report.ok);
    assert_eq!(report.records, 100);
    let records = store.records().expect("records");
    let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
    assert_eq!(seqs, (1..=100).collect::<Vec<_>>());
}
