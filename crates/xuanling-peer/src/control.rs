//! Emergency stop (contract C-04).
//!
//! `stop.json` is the single switch: while it exists the mailbox neither sends
//! nor accepts frames. It is written atomically before anything is logged and
//! is independent of the log, so a corrupt or locked log never prevents a
//! stop. An unreadable `stop.json` still counts as stopped. Only `resume`
//! removes it, and resume is a CLI command only (never an MCP tool).

use std::io::ErrorKind;

use serde::{Deserialize, Serialize};

use crate::config::write_json;
use crate::datadir::{DataDir, sync_dir};
use crate::error::{ErrorCode, PeerError, Result};
use crate::log::{Event, LogStore};
use crate::schema::now_rfc3339;

pub const STOP_SCHEMA: &str = "xuanling.peer.stop/1";
pub const MAX_REASON_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopState {
    pub schema: String,
    pub since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Whether the audit event reached the log (it is best effort).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Audit {
    Logged,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct StopOutcome {
    pub stopped: bool,
    pub already_stopped: bool,
    pub since: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub audit: Audit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_error: Option<ErrorCode>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResumeOutcome {
    pub stopped: bool,
    pub audit: Audit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_error: Option<ErrorCode>,
}

/// Current stop state, read fresh from disk on every call.
pub fn state(dir: &DataDir) -> Result<Option<StopState>> {
    match std::fs::read(dir.stop_path()) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            StopState {
                schema: STOP_SCHEMA.to_string(),
                since: "unknown".to_string(),
                reason: Some("stop.json is unreadable; treated as stopped".to_string()),
            }
        }))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PeerError::storage("read stop.json", &error)),
    }
}

/// `STOPPED{since, reason}` when stopped.
pub fn ensure_running(dir: &DataDir) -> Result<()> {
    match state(dir)? {
        Some(state) => Err(stopped_error(&state)),
        None => Ok(()),
    }
}

pub fn stopped_error(state: &StopState) -> PeerError {
    let mut error = PeerError::new(
        ErrorCode::Stopped,
        "mailbox is stopped; run `xuanling-peer resume` to continue",
    )
    .with("since", state.since.clone());
    if let Some(reason) = &state.reason {
        error = error.with("reason", reason.clone());
    }
    error
}

/// Write `stop.json` (if not already stopped), then try to log `stopped`.
pub fn stop(dir: &DataDir, reason: Option<String>) -> Result<StopOutcome> {
    if !dir.root().is_dir() {
        return Err(PeerError::new(
            ErrorCode::NotInitialized,
            "data directory does not exist",
        ));
    }
    if let Some(reason) = &reason
        && (reason.chars().count() > MAX_REASON_CHARS || reason.chars().any(char::is_control))
    {
        return Err(PeerError::invalid_argument(
            "reason must be at most 256 characters without control characters",
        )
        .with("field", "reason"));
    }
    if let Some(existing) = state(dir)? {
        return Ok(StopOutcome {
            stopped: true,
            already_stopped: true,
            since: existing.since,
            reason: existing.reason,
            audit: Audit::Skipped,
            audit_error: None,
        });
    }
    let state = StopState {
        schema: STOP_SCHEMA.to_string(),
        since: now_rfc3339(),
        reason,
    };
    write_json(&dir.stop_path(), &state)?;
    let audit_error = audit(
        dir,
        Event::Stopped {
            reason: state.reason.clone(),
        },
    );
    Ok(StopOutcome {
        stopped: true,
        already_stopped: false,
        since: state.since,
        reason: state.reason,
        audit: if audit_error.is_none() {
            Audit::Logged
        } else {
            Audit::Skipped
        },
        audit_error,
    })
}

/// Remove `stop.json`, then try to log `resumed`. `NOT_STOPPED` is a no-op.
pub fn resume(dir: &DataDir) -> Result<ResumeOutcome> {
    if state(dir)?.is_none() {
        return Err(PeerError::new(
            ErrorCode::NotStopped,
            "mailbox is not stopped",
        ));
    }
    match std::fs::remove_file(dir.stop_path()) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(PeerError::storage("remove stop.json", &error)),
    }
    sync_dir(dir.root())?;
    let audit_error = audit(dir, Event::Resumed);
    Ok(ResumeOutcome {
        stopped: false,
        audit: if audit_error.is_none() {
            Audit::Logged
        } else {
            Audit::Skipped
        },
        audit_error,
    })
}

fn audit(dir: &DataDir, event: Event) -> Option<ErrorCode> {
    LogStore::open(dir.clone())
        .and_then(|log| log.append(event))
        .err()
        .map(|error| error.code)
}
