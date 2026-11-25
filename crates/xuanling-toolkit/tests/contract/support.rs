//! Shared fixtures for the contract suite.

use std::sync::OnceLock;

use xuanling_toolkit::{ToolkitConfig, ToolkitState};

/// One toolkit state for the whole contract binary, so ChangeSet ids and
/// session ids issued by one call resolve in the next, as they would for a
/// long-lived host. Tests that need isolation build their own state.
pub fn state() -> ToolkitState {
    static STATE: OnceLock<ToolkitState> = OnceLock::new();
    STATE
        .get_or_init(|| {
            ToolkitState::new(ToolkitConfig::new(
                std::env::temp_dir().join("xuanling-toolkit-contract-artifacts"),
            ))
        })
        .clone()
}

/// Default process cleanup (drain) deadline the shared [`state`] runs with.
#[cfg(unix)]
pub const DEFAULT_CLEANUP_TIMEOUT_MS: u64 = 5_000;

/// A descendant that leaves the child's process group with `setsid()` while
/// keeping the inherited stdout/stderr pipes open (process-area plan P1).
///
/// Killing the child's process group cannot reach it, so the toolkit's output
/// pipes never see EOF. The fixture uses `perl` because `setsid(1)` is not
/// available on macOS. The direct child forks; the fork calls `setsid()`,
/// publishes its pid and then writes `tick\n` to the inherited stdout every
/// 100 ms for up to 60 s, exiting as soon as a write fails (EPIPE/SIGPIPE).
/// So once the toolkit closes its read end the descendant dies on its own,
/// which is how the tests observe that no reader was leaked. The direct
/// child waits for the pid, prints `before\n`, then exits (`parent_exits`)
/// or sleeps 60 s. Dropping the fixture SIGKILLs the descendant.
#[cfg(unix)]
pub struct EscapedDescendant {
    _dir: tempfile::TempDir,
    pid_file: std::path::PathBuf,
}

#[cfg(unix)]
const ESCAPED_DESCENDANT_SCRIPT: &str = r#"
use POSIX ();
$| = 1;
$SIG{PIPE} = 'DEFAULT';
my ($pid_file, $mode) = @ARGV;
my $pid = fork();
die "fork: $!" unless defined $pid;
if ($pid == 0) {
    POSIX::setsid() or die "setsid: $!";
    open(my $fh, ">", "$pid_file.tmp") or die "open: $!";
    print $fh $$;
    close $fh;
    rename("$pid_file.tmp", $pid_file) or die "rename: $!";
    for (1..600) {
        print "tick\n" or exit 0;
        select(undef, undef, undef, 0.1);
    }
    exit 0;
}
select(undef, undef, undef, 0.01) until -e $pid_file;
print "before\n";
exit 0 if $mode eq "exit";
sleep 60;
"#;

#[cfg(unix)]
impl EscapedDescendant {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("escaped.pid");
        Self {
            _dir: dir,
            pid_file,
        }
    }

    /// `perl` argv. `parent_exits=true` makes the direct child exit right
    /// after printing; otherwise it stays alive for 60 s.
    pub fn args(&self, parent_exits: bool) -> Vec<String> {
        vec![
            "-e".to_string(),
            ESCAPED_DESCENDANT_SCRIPT.to_string(),
            self.pid_file.to_string_lossy().into_owned(),
            if parent_exits { "exit" } else { "stay" }.to_string(),
        ]
    }

    pub fn pid(&self) -> Option<i32> {
        std::fs::read_to_string(&self.pid_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
    }

    fn is_alive(&self) -> bool {
        let Some(pid) = self.pid() else {
            return false;
        };
        // SAFETY: signal 0 only probes the exact test-spawned PID.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Wait for the escaped descendant to exist (its pid file is published).
    pub async fn wait_started(&self) {
        for _ in 0..200 {
            if self.is_alive() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("escaped descendant never started");
    }

    /// The descendant only exits early when its stdout write fails, i.e. when
    /// every read end of the pipe was closed. Asserting that it is gone shortly
    /// after the tool call returned proves the toolkit did not leak a reader.
    pub async fn assert_dies_of_closed_pipe(&self) {
        assert!(self.pid().is_some(), "escaped descendant never started");
        for _ in 0..60 {
            if !self.is_alive() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("escaped descendant still writes: the toolkit kept a pipe read end open");
    }
}

#[cfg(unix)]
impl Drop for EscapedDescendant {
    fn drop(&mut self) {
        if let Some(pid) = self.pid() {
            // SAFETY: SIGKILL to the exact PID this fixture spawned.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// Assert the cleanup report a process call attaches when its output drains
/// were cut off at the cleanup deadline (P1 contract). `stream` must be one
/// of the reported incomplete streams.
#[cfg(unix)]
pub fn assert_drain_deadline_report(
    report: &serde_json::Value,
    cleanup_timeout_ms: u64,
    stream: &str,
) {
    assert_eq!(
        report["status"],
        serde_json::json!("drain_deadline_exceeded"),
        "cleanup report must name the drain deadline: {report}"
    );
    assert_eq!(
        report["cleanup_timeout_ms"],
        serde_json::json!(cleanup_timeout_ms),
        "cleanup report must carry the configured deadline: {report}"
    );
    assert_eq!(
        report["side_effect"],
        serde_json::json!("unknown"),
        "an escaped descendant leaves side effects unknown: {report}"
    );
    let streams = report["incomplete_streams"]
        .as_array()
        .unwrap_or_else(|| panic!("incomplete_streams must be an array: {report}"));
    assert!(
        streams.iter().any(|s| s == stream),
        "{stream} was held open by the escaped descendant: {report}"
    );
}
