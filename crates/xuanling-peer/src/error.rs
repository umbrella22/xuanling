//! Typed error codes shared by the CLI, the daemon wire replies and MCP tools.
//!
//! Error messages and details never carry message bodies: callers only put
//! field names, ids, sizes and hashes into them.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Stable, machine-readable error codes (`SCREAMING_SNAKE_CASE` on the wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    NotImplemented,
    UnsupportedSchema,
    InvalidMessage,
    InvalidArgument,
    NotInitialized,
    AlreadyInitialized,
    StorageError,
    LockTimeout,
    LogCorrupt,
    MessageTooLarge,
    RateLimited,
    InboxFull,
    Stopped,
    NotStopped,
    NotFound,
    AlreadyAcked,
    UnknownPeer,
    WrongRecipient,
    DuplicateOk,
    IdConflict,
    PeerUnreachable,
    NotLoopback,
    Timeout,
    ProtocolError,
}

impl ErrorCode {
    /// The wire spelling of the code, e.g. `LOG_CORRUPT`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotImplemented => "NOT_IMPLEMENTED",
            Self::UnsupportedSchema => "UNSUPPORTED_SCHEMA",
            Self::InvalidMessage => "INVALID_MESSAGE",
            Self::InvalidArgument => "INVALID_ARGUMENT",
            Self::NotInitialized => "NOT_INITIALIZED",
            Self::AlreadyInitialized => "ALREADY_INITIALIZED",
            Self::StorageError => "STORAGE_ERROR",
            Self::LockTimeout => "LOCK_TIMEOUT",
            Self::LogCorrupt => "LOG_CORRUPT",
            Self::MessageTooLarge => "MESSAGE_TOO_LARGE",
            Self::RateLimited => "RATE_LIMITED",
            Self::InboxFull => "INBOX_FULL",
            Self::Stopped => "STOPPED",
            Self::NotStopped => "NOT_STOPPED",
            Self::NotFound => "NOT_FOUND",
            Self::AlreadyAcked => "ALREADY_ACKED",
            Self::UnknownPeer => "UNKNOWN_PEER",
            Self::WrongRecipient => "WRONG_RECIPIENT",
            Self::DuplicateOk => "DUPLICATE_OK",
            Self::IdConflict => "ID_CONFLICT",
            Self::PeerUnreachable => "PEER_UNREACHABLE",
            Self::NotLoopback => "NOT_LOOPBACK",
            Self::Timeout => "TIMEOUT",
            Self::ProtocolError => "PROTOCOL_ERROR",
        }
    }

    /// Codes that report an idempotent no-op rather than a failure.
    pub fn is_benign(self) -> bool {
        matches!(
            self,
            Self::NotStopped | Self::AlreadyAcked | Self::DuplicateOk
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A typed failure: code, human message and structured details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub details: Map<String, Value>,
}

impl PeerError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Map::new(),
        }
    }

    /// Attach one structured detail (never a message body).
    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.details.insert(key.to_string(), value.into());
        self
    }

    pub fn not_implemented(what: &str) -> Self {
        Self::new(
            ErrorCode::NotImplemented,
            format!("{what} is not implemented"),
        )
    }

    pub fn invalid_message(field: &str, reason: &str) -> Self {
        Self::new(
            ErrorCode::InvalidMessage,
            format!("invalid message field `{field}`: {reason}"),
        )
        .with("field", field)
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    pub fn storage(context: &str, error: &std::io::Error) -> Self {
        Self::new(ErrorCode::StorageError, format!("{context}: {error}"))
    }

    /// JSON object used for CLI stdout/stderr lines and MCP structured errors.
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("ok".into(), Value::Bool(false));
        object.insert("code".into(), Value::String(self.code.as_str().into()));
        object.insert("message".into(), Value::String(self.message.clone()));
        if !self.details.is_empty() {
            object.insert("details".into(), Value::Object(self.details.clone()));
        }
        Value::Object(object)
    }
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PeerError {}

pub type Result<T> = std::result::Result<T, PeerError>;
