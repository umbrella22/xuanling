//! Optional macOS desktop notification for `serve --notify` (contract C-09).
//!
//! This is the only module in the crate that creates a process. It runs the
//! fixed `/usr/bin/osascript` program with a fixed script; the sender, kind
//! and sanitized title are passed as separate argv items and are never part of
//! the script source. The body and references are never used. Failures only
//! print a warning on stderr and never affect the protocol reply.

use std::process::{Command, Stdio};

use serde_json::json;

use crate::hook::sanitize_title;
use crate::schema::Message;

/// Whether notifications can be shown on this platform.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// Absolute path, so `PATH` cannot redirect the notification program.
pub const OSASCRIPT: &str = "/usr/bin/osascript";

/// The fixed AppleScript, one `-e` argument per line.
pub const SCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)",
    "end run",
];

/// `osascript` arguments: the fixed script, then sender, kind and title.
pub fn build_osascript_argv(sender: &str, kind: &str, title: &str) -> Vec<String> {
    let mut argv = Vec::with_capacity(SCRIPT.len() * 2 + 3);
    for line in SCRIPT {
        argv.push("-e".to_string());
        argv.push(line.to_string());
    }
    argv.push(sanitize_title(sender));
    argv.push(kind.to_string());
    argv.push(sanitize_title(title));
    argv
}

/// Arguments for one received message (metadata only).
pub fn argv_for(message: &Message) -> Vec<String> {
    build_osascript_argv(&message.from, message.kind.as_str(), &message.title)
}

/// Show a notification without waiting for it; a no-op off macOS.
pub fn notify(message: &Message) {
    if !SUPPORTED {
        return;
    }
    let argv = argv_for(message);
    std::thread::spawn(move || {
        let status = Command::new(OSASCRIPT)
            .args(&argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let problem = match status {
            Ok(status) if status.success() => return,
            Ok(status) => format!("osascript exited with {status}"),
            Err(error) => format!("cannot run osascript: {error}"),
        };
        eprintln!(
            "{}",
            json!({"event": "warning", "code": "NOTIFY_FAILED", "message": problem})
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Draft, Kind};

    const BODY: &str = "NOTIFY-BODY-SENTINEL-55e1";
    const REF: &str = "NOTIFY-REF-SENTINEL-0b7d";

    fn message(title: &str) -> Message {
        Message::new(Draft {
            from: "alice".into(),
            to: "bob".into(),
            kind: Some(Kind::Question),
            title: title.into(),
            body: BODY.into(),
            refs: vec![REF.into()],
            in_reply_to: None,
        })
        .expect("message")
    }

    #[test]
    fn notify_argv_has_no_body() {
        let argv = argv_for(&message("Review W2?"));
        assert_eq!(argv.len(), 9);
        assert!(
            argv.iter()
                .all(|arg| !arg.contains(BODY) && !arg.contains(REF))
        );
        assert_eq!(&argv[6..], ["alice", "question", "Review W2?"]);
    }

    #[test]
    fn notify_script_is_fixed_and_title_is_data() {
        let hostile = "\" & (do shell script \"touch /tmp/pwned\") & \"\nline2\u{1b}[31m";
        let argv = argv_for(&message(hostile));
        let script: Vec<&str> = argv[..6].iter().map(String::as_str).collect();
        assert_eq!(
            script,
            ["-e", SCRIPT[0], "-e", SCRIPT[1], "-e", SCRIPT[2]],
            "script source never depends on message data"
        );
        let title = &argv[8];
        assert!(!title.contains('\n') && !title.contains('\u{1b}') && !title.contains('"'));
        assert!(
            title.contains("do shell script"),
            "title is passed as inert data"
        );
    }
}
