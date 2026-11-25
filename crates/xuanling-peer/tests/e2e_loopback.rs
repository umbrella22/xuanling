//! Contract C-05 (with C-03/C-04 over the wire, C-10, C-11): two identities
//! exchange messages through real `serve` and `send` processes on 127.0.0.1.

mod support;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

use serde_json::Value;
use support::*;
use xuanling_peer::config::{Limits, RateLimit};
use xuanling_peer::datadir::DataDir;

/// A running `serve`, synchronized on its readiness line (no sleeps).
struct Serve {
    child: Child,
    addr: SocketAddr,
    stderr: Option<JoinHandle<String>>,
}

impl Serve {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(exe())
            .args([
                "serve",
                "--data-dir",
                path_str(dir),
                "--listen",
                "127.0.0.1:0",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn serve");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        stdout.read_line(&mut line).expect("readiness line");
        let ready: Value = serde_json::from_str(&line).unwrap_or_else(|_| {
            let _ = child.kill();
            panic!("serve did not report readiness: {line:?}")
        });
        assert_eq!(ready["event"], "listening", "{ready}");
        let addr: SocketAddr = ready["addr"].as_str().expect("addr").parse().expect("addr");
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        let mut pipe = child.stderr.take().expect("stderr");
        let stderr = Some(std::thread::spawn(move || {
            let mut text = String::new();
            let _ = pipe.read_to_string(&mut text);
            text
        }));
        std::thread::spawn(move || {
            let mut rest = String::new();
            let _ = stdout.read_to_string(&mut rest);
        });
        Self {
            child,
            addr,
            stderr,
        }
    }

    /// Kill the daemon and return everything it wrote to stderr.
    fn stop(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stderr
            .take()
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default()
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Pair {
    _temp: tempfile::TempDir,
    alice: PathBuf,
    bob: PathBuf,
}

fn pair() -> Pair {
    let temp = tempfile::tempdir().expect("tempdir");
    let alice = temp.path().join("alice");
    let bob = temp.path().join("bob");
    assert_ok(&peer_in(&alice, &["init"], &["--name", "alice"]));
    assert_ok(&peer_in(&bob, &["init"], &["--name", "bob"]));
    // Alice never serves in these tests; her registered address is unused.
    assert_ok(&peer_in(
        &bob,
        &["peers", "add"],
        &["alice", "--addr", "127.0.0.1:9"],
    ));
    Pair {
        _temp: temp,
        alice,
        bob,
    }
}

fn register(dir: &Path, name: &str, addr: SocketAddr) {
    assert_ok(&peer_in(
        dir,
        &["peers", "add"],
        &[name, "--addr", &addr.to_string()],
    ));
}

fn send(from: &Path, to: &str, title: &str, body: &str) -> std::process::Output {
    peer_in(
        from,
        &["send"],
        &[
            "--to", to, "--kind", "question", "--title", title, "--body", body,
        ],
    )
}

fn count(dir: &Path, event: &str) -> usize {
    log_text(dir)
        .matches(&format!("\"type\":\"{event}\""))
        .count()
}

fn free_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr")
}

fn write_limits(dir: &Path, limits: &Limits) {
    limits.save(&DataDir::new(dir)).expect("save limits");
}

#[test]
fn e2e_question_roundtrip() {
    let pair = pair();
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    let body = "Can you check W2?\n\u{1b}[31m{\"jsonrpc\":\"2.0\"}\n中文 🦀\n";
    let file = pair.alice.join("body.txt");
    std::fs::write(&file, body).expect("body file");

    let sent = assert_ok(&peer_in(
        &pair.alice,
        &["send"],
        &[
            "--to",
            "bob",
            "--kind",
            "question",
            "--title",
            "Review",
            "--body-file",
            path_str(&file),
            "--ref",
            "docs/plans/x.md",
        ],
    ));
    assert_eq!(sent["status"], "delivered");
    let id = sent["id"].as_str().expect("id").to_string();

    let unread = assert_ok(&peer_in(&pair.bob, &["unread"], &[]));
    assert_eq!(unread["count"], 1);
    assert_eq!(unread["messages"][0]["id"], id.as_str());
    let read = assert_ok(&peer_in(&pair.bob, &["read"], &[&id]));
    assert_eq!(
        read["message"]["body"].as_str().expect("body").as_bytes(),
        body.as_bytes()
    );
    assert_eq!(read["message"]["from"], "alice");
    assert_eq!(read["message"]["refs"][0], "docs/plans/x.md");

    assert_eq!(count(&pair.alice, "outgoing"), 1);
    assert!(log_text(&pair.alice).contains("\"status\":\"delivered\""));
    assert_eq!(count(&pair.bob, "received"), 1);
    assert_ok(&peer_in(&pair.alice, &["verify"], &[]));
    assert_ok(&peer_in(&pair.bob, &["verify"], &[]));

    let all = assert_ok(&peer_in(&pair.alice, &["list"], &["--all"]));
    assert_eq!(all["messages"][0]["direction"], "outgoing");
    assert_eq!(all["messages"][0]["delivery"], "delivered");
    let stderr = serve.stop();
    assert!(
        !stderr.contains("Can you check"),
        "serve stderr leaked body"
    );
}

#[test]
fn e2e_duplicate_is_idempotent() {
    let pair = pair();
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    let sent = assert_ok(&send(&pair.alice, "bob", "Once", "only once"));
    let id = sent["id"].as_str().expect("id");

    let again = assert_ok(&peer_in(&pair.alice, &["send"], &["--retry", id]));
    assert_eq!(again["status"], "duplicate_ok");
    assert_eq!(again["id"], id);
    assert_eq!(count(&pair.bob, "received"), 1, "no duplicate append");
    assert_eq!(count(&pair.bob, "rejected_inbound"), 0);
    assert_eq!(
        count(&pair.alice, "outgoing"),
        1,
        "retry reuses the outgoing record"
    );
    assert_ok(&peer_in(&pair.bob, &["verify"], &[]));
    drop(serve);
}

#[test]
fn e2e_unreachable_records_delivery() {
    let pair = pair();
    register(&pair.alice, "bob", free_port());
    let failed = send(&pair.alice, "bob", "Hello?", "anyone");
    let error = assert_err(&failed, "PEER_UNREACHABLE");
    let id = error["details"]["id"].as_str().expect("id").to_string();
    assert!(log_text(&pair.alice).contains("\"status\":\"unreachable\""));
    assert_eq!(count(&pair.alice, "outgoing"), 1);

    let unknown = send(&pair.alice, "carol", "Hi", "x");
    assert_err(&unknown, "UNKNOWN_PEER");
    assert_eq!(
        count(&pair.alice, "outgoing"),
        1,
        "unknown peer is not logged"
    );

    // Retry with the same id once bob is up: delivered exactly once.
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    let retried = assert_ok(&peer_in(&pair.alice, &["send"], &["--retry", &id]));
    assert_eq!(retried["status"], "delivered");
    assert_eq!(retried["retry"], true);
    assert_eq!(count(&pair.bob, "received"), 1);
    assert_ok(&peer_in(&pair.alice, &["verify"], &[]));
    drop(serve);
}

#[test]
fn e2e_stop_blocks_running_daemon() {
    let pair = pair();
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);

    assert_ok(&peer_in(&pair.bob, &["stop"], &["--reason", "drill"]));
    let before = log_text(&pair.bob);
    let refused = send(&pair.alice, "bob", "During stop", BODY_SENTINEL);
    let error = assert_err(&refused, "STOPPED");
    assert_eq!(error["details"]["reason"], "drill");
    assert_eq!(
        log_text(&pair.bob),
        before,
        "nothing persisted while stopped"
    );
    assert!(!stderr(&refused).contains(BODY_SENTINEL));

    // Restarting serve does not clear the stop.
    let stderr_text = serve.stop();
    assert!(!stderr_text.contains(BODY_SENTINEL));
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    assert_err(&send(&pair.alice, "bob", "After restart", "x"), "STOPPED");
    assert_eq!(count(&pair.bob, "received"), 0);

    assert_ok(&peer_in(&pair.bob, &["resume"], &[]));
    assert_eq!(
        assert_ok(&send(&pair.alice, "bob", "After resume", "x"))["status"],
        "delivered"
    );
    assert_eq!(count(&pair.bob, "received"), 1);

    // Sender-side stop: no network, no outgoing record.
    assert_ok(&peer_in(&pair.alice, &["stop"], &[]));
    let outgoing = count(&pair.alice, "outgoing");
    assert_err(&send(&pair.alice, "bob", "Sender stopped", "x"), "STOPPED");
    assert_eq!(count(&pair.alice, "outgoing"), outgoing);
    assert_eq!(count(&pair.bob, "received"), 1);
    drop(serve);
}

#[test]
fn e2e_limits_over_wire() {
    let pair = pair();
    write_limits(
        &pair.bob,
        &Limits {
            max_message_bytes: 1024,
            rate_per_sender: RateLimit {
                count: 2,
                window_secs: 60,
            },
            ..Limits::default()
        },
    );
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);

    let big = send(&pair.alice, "bob", "Big", &"a".repeat(2000));
    let error = assert_err(&big, "MESSAGE_TOO_LARGE");
    assert_eq!(error["details"]["limit"], 1024);
    assert_eq!(error["details"]["remote"], true);

    assert_ok(&send(&pair.alice, "bob", "one", "1"));
    assert_ok(&send(&pair.alice, "bob", "two", "2"));
    let limited = assert_err(&send(&pair.alice, "bob", "three", "3"), "RATE_LIMITED");
    assert!(
        limited["details"]["retry_after_secs"]
            .as_u64()
            .expect("retry")
            >= 1
    );
    assert_eq!(count(&pair.bob, "received"), 2);
    assert_eq!(count(&pair.bob, "rejected_inbound"), 2);
    let rejected = log_text(&pair.bob);
    assert!(rejected.contains("\"code\":\"MESSAGE_TOO_LARGE\""));
    assert!(rejected.contains("\"code\":\"RATE_LIMITED\""));
    drop(serve);
}

#[test]
fn e2e_inbox_full_and_recipient_checks() {
    let pair = pair();
    write_limits(
        &pair.bob,
        &Limits {
            inbox_capacity: 1,
            ..Limits::default()
        },
    );
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    let first = assert_ok(&send(&pair.alice, "bob", "one", "1"));
    let full = assert_err(&send(&pair.alice, "bob", "two", "2"), "INBOX_FULL");
    assert_eq!(full["details"]["capacity"], 1);
    assert_ok(&peer_in(
        &pair.bob,
        &["ack"],
        &[first["id"].as_str().expect("id")],
    ));
    assert_ok(&send(&pair.alice, "bob", "three", "3"));

    // Alice addresses "carol" but the address is bob's mailbox.
    register(&pair.alice, "carol", serve.addr);
    assert_err(
        &send(&pair.alice, "carol", "Hi carol", "x"),
        "WRONG_RECIPIENT",
    );

    // A sender bob has not registered.
    let temp = tempfile::tempdir().expect("tempdir");
    let mallory = temp.path().join("mallory");
    assert_ok(&peer_in(&mallory, &["init"], &["--name", "mallory"]));
    register(&mallory, "bob", serve.addr);
    assert_err(&send(&mallory, "bob", "Let me in", "x"), "UNKNOWN_PEER");
    assert_eq!(count(&pair.bob, "received"), 2);
    assert_ok(&peer_in(&pair.bob, &["verify"], &[]));
    drop(serve);
}

#[test]
fn listen_rejects_non_loopback() {
    let pair = pair();
    for listen in ["0.0.0.0:0", "[::]:0", "192.168.1.10:0"] {
        let output = peer_in(&pair.bob, &["serve"], &["--listen", listen]);
        assert_err(&output, "NOT_LOOPBACK");
        assert!(output.stdout.is_empty(), "no readiness line for {listen}");
    }
    assert_err(
        &peer_in(
            &pair.alice,
            &["peers", "add"],
            &["bob", "--addr", "0.0.0.0:4000"],
        ),
        "NOT_LOOPBACK",
    );
}

#[test]
fn oversized_frame_header_rejected_without_alloc() {
    let pair = pair();
    let serve = Serve::start(&pair.bob);
    let mut stream = TcpStream::connect(serve.addr).expect("connect");
    stream.write_all(&u32::MAX.to_be_bytes()).expect("header");
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).expect("reply header");
    let mut payload = vec![0u8; u32::from_be_bytes(header) as usize];
    stream.read_exact(&mut payload).expect("reply payload");
    let reply: Value = serde_json::from_slice(&payload).expect("reply json");
    assert_eq!(reply["status"], "rejected");
    assert_eq!(reply["code"], "MESSAGE_TOO_LARGE");
    drop(stream);

    // Garbage that is within the limit is rejected as invalid, metadata only.
    let mut stream = TcpStream::connect(serve.addr).expect("connect");
    let junk = format!("{{\"type\":\"deliver\",\"message\":{{\"body\":\"{BODY_SENTINEL}\"}}}}");
    stream
        .write_all(&(junk.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(junk.as_bytes()))
        .expect("frame");
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).expect("reply");
    let reply: Value = serde_json::from_slice(&reply[4..]).expect("reply json");
    assert_eq!(reply["code"], "INVALID_MESSAGE");
    assert!(!reply.to_string().contains(BODY_SENTINEL));

    // The daemon keeps serving afterwards.
    register(&pair.alice, "bob", serve.addr);
    assert_ok(&send(&pair.alice, "bob", "still up", "x"));
    let log = log_text(&pair.bob);
    assert!(log.contains(&format!("\"size\":{}", u32::MAX)));
    assert!(
        !log.contains(BODY_SENTINEL),
        "rejections never store content"
    );
    assert_ok(&peer_in(&pair.bob, &["verify"], &[]));
    drop(serve);
}

#[test]
fn reply_has_no_body() {
    let pair = pair();
    write_limits(
        &pair.bob,
        &Limits {
            max_message_bytes: 512,
            ..Limits::default()
        },
    );
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    register(&pair.alice, "carol", serve.addr);
    let padded = format!("{BODY_SENTINEL}{}", "p".repeat(1000));
    for (to, body, code) in [
        ("bob", padded.as_str(), "MESSAGE_TOO_LARGE"),
        ("carol", BODY_SENTINEL, "WRONG_RECIPIENT"),
    ] {
        let output = send(&pair.alice, to, BODY_SENTINEL, body);
        assert_err(&output, code);
        assert!(
            !stderr(&output).contains(BODY_SENTINEL),
            "{code} reply leaked"
        );
        assert!(output.stdout.is_empty());
    }
    let bob_log = log_text(&pair.bob);
    assert!(
        !bob_log.contains(BODY_SENTINEL),
        "rejected_inbound leaked content"
    );
    let stderr_text = serve.stop();
    assert!(
        !stderr_text.contains(BODY_SENTINEL),
        "serve stderr leaked content"
    );
}

#[test]
fn inbound_body_never_executed_over_wire() {
    let pair = pair();
    let serve = Serve::start(&pair.bob);
    register(&pair.alice, "bob", serve.addr);
    let marker = pair.bob.join("marker");
    let body = format!(
        "touch {0}\n$(touch {0})\n`touch {0}`\n{{\"jsonrpc\":\"2.0\",\"method\":\"tools/call\",\"params\":{{\"name\":\"exec\",\"arguments\":{{\"cmd\":\"touch {0}\"}}}}}}",
        marker.display()
    );
    let sent = assert_ok(&send(
        &pair.alice,
        "bob",
        &format!("$(touch {})", marker.display()),
        &body,
    ));
    let id = sent["id"].as_str().expect("id");
    assert_ok(&peer_in(&pair.bob, &["read"], &[id]));
    let hook = peer_in(&pair.bob, &["unread"], &["--format", "hook"]);
    assert!(hook.status.success());
    drop(serve);
    assert!(!marker.exists(), "message content was executed");
}
